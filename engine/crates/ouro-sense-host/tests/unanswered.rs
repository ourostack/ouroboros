//! Which of a person's messages have had no word in the place they wrote them (ouroboros#4251).

use crate::common::*;
use ouro_arc::{InboundEvent, TurnStatus};
use ouro_core::exec::{CancelToken, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::{Copies, Say};
use ouro_sense_host::runner::{ApprovalDecision, ReplyTo, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::{Capabilities, InboundParams, RpcError, SenseClient, code};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The quiet that ends a burst: the host's own default, as in `live_steering.rs`, where a slow CI
/// runner took over 300 ms between two sends and split one burst into two turns.
const BURST_MS: u64 = 3_000;

/// Nora's chat. Each of its turns waits at `gate`.
struct Chat {
    rig: Rig,
    client: SenseClient,
    rec: Arc<Recorder>,
    gate: Arc<Gate>,
}

impl Chat {
    fn new(settle_ms: u64) -> Self {
        Self::whose_turns(settle_ms, |_, _| TurnReply::Silent)
    }

    fn whose_turns(
        settle_ms: u64,
        end: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        Self::after(settle_ms, end, |_| {})
    }

    /// `before` runs before the chat connects, so it can journal what an earlier run took in.
    fn after(
        settle_ms: u64,
        end: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
        before: impl FnOnce(&Rig),
    ) -> Self {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let runner = FnRunner::new(move |req, say| {
            held.pass();
            end(req, say)
        });
        let rig = rig_with(runner, |c| c.settle_ms = settle_ms);
        before(&rig);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
        assert!(client.wait_connected(T));
        Self {
            rig,
            client,
            rec,
            gate,
        }
    }

    fn send(&self, id: &str, text: &str, about: impl FnOnce(&mut InboundParams)) {
        let mut said = message(id, text);
        about(&mut said);
        self.client.send_inbound(&said).unwrap();
    }

    fn in_main(&self, id: &str, text: &str) {
        self.send(id, text, |_| {});
    }

    fn in_thread(&self, id: &str, root: &str, text: &str) {
        self.send(id, text, |said| {
            said.transport_meta["reply_to"] = json!({"message_id": root});
        });
    }

    /// The messages with no word where they were written, as the running turn is told.
    fn left(&self) -> Vec<String> {
        let left = self.rig.host.unanswered("chat-dm", "c1");
        left.into_iter().map(|m| m.message_id.unwrap()).collect()
    }

    fn word(&self, to: Option<&str>, key: &str) -> Result<(), String> {
        let host = &self.rig.host;
        host.send_proactive_with_attachments("chat", "c1", to, "Yes.", &[], key)
            .map(|_| ())
    }

    fn heart(&self, id: &str) {
        let to = ReplyTo {
            sense: "chat".into(),
            conversation_id: "c1".into(),
            message_id: Some(id.into()),
            in_reply_to: None,
        };
        self.rig.host.react_to_message(&to, "heart", id).unwrap();
    }

    fn end_turn(&self) {
        self.gate.release();
        assert!(self.rig.host.wait_idle(T));
    }

    fn end(self) {
        self.end_turn();
        self.client.shutdown();
    }
}

fn chat_caps() -> Capabilities {
    Capabilities {
        typing: true,
        reactions: true,
        streaming_edits: true,
        ..text_caps()
    }
}

fn message(id: &str, text: &str) -> InboundParams {
    let mut said = inbound("chat-dm", "c1", "alice-ext", id, text);
    said.transport_meta = json!({"message_id": id});
    said
}

#[test]
fn only_a_word_where_it_was_written_takes_a_message_off_the_list() {
    let chat = Chat::new(0);
    chat.in_main("main", "is the shed open?");
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["main"]);
    chat.word(Some("elsewhere"), "w1").unwrap();
    assert_eq!(chat.left(), ["main"]);
    // A reply under a message in the main chat is a word to that one.
    chat.word(Some("main"), "w2").unwrap();
    assert!(chat.left().is_empty());
    chat.end_turn();

    chat.in_thread("van", "root", "ask Theo about the van");
    chat.gate.wait_reached(2);
    chat.word(None, "w3").unwrap();
    assert_eq!(chat.left(), ["van"]);
    chat.end_turn();
    chat.in_main("next", "and the hose?");
    chat.gate.wait_reached(3);
    assert_eq!(chat.left(), ["van", "next"]);
    chat.word(Some("root"), "w4").unwrap();
    assert_eq!(chat.left(), ["next"]);
    chat.end();
}

#[test]
fn a_word_in_another_topic_does_not_answer_what_was_left_here() {
    let chat = Chat::whose_turns(0, |req, _| {
        if req.session_id.ends_with("#van") {
            TurnReply::Text("At two.".into())
        } else {
            TurnReply::Silent
        }
    });
    chat.in_main("first", "ask Theo about the hose");
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["first"]);
    chat.end_turn();
    chat.send("other", "when does the van come?", |said| {
        said.thread_id = Some("van".into());
    });
    chat.gate.wait_reached(2);
    chat.end_turn();
    let sent = chat.rec.outbound.lock().unwrap();
    assert_eq!(sent.last().unwrap().thread_id.as_deref(), Some("van"));
    drop(sent);
    chat.in_main("next", "and the gate?");
    chat.gate.wait_reached(3);
    assert_eq!(chat.left(), ["first", "next"]);
    chat.end();
}

/// A tapback runs no model and a failed turn runs again, so neither uses up the one turn a
/// message that was left is still shown to.
#[test]
fn a_message_left_behind_waits_for_a_turn_that_finishes_after_being_told_of_it() {
    let chat = Chat::whose_turns(0, |req, _| match req.text.contains("this one fails") {
        true => TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: "no".into(),
        },
        false => TurnReply::Silent,
    });
    chat.in_thread("van", "root", "ask Theo about the van");
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["van"]);
    chat.end_turn();
    chat.send("heart", "", |said| {
        said.content_blocks = vec![ouro_sense_sdk::ContentBlock::Reaction {
            target_external_id: "m1".into(),
            name: "heart".into(),
        }];
    });
    assert!(chat.rig.host.wait_idle(T));

    let told = |chat: &Chat| chat.left().contains(&"van".into());
    chat.in_main("fails", "this one fails");
    chat.gate.wait_reached(2);
    assert!(told(&chat));
    chat.end_turn();
    chat.in_main("next", "and the hose?");
    chat.gate.wait_reached(3);
    assert!(told(&chat));
    chat.end_turn();
    chat.in_main("last", "good night");
    chat.gate.wait_reached(4);
    assert!(!told(&chat));
    chat.end();
}

#[test]
fn a_reply_that_may_have_arrived_is_not_called_no_word() {
    let chat = Chat::new(0);
    chat.in_thread("van", "root", "ask Theo about the van");
    chat.gate.wait_reached(1);
    let unsure = || -> Vec<bool> {
        let left = chat.rig.host.unanswered("chat-dm", "c1");
        left.into_iter().map(|m| m.unsure).collect()
    };
    assert_eq!(unsure(), [false]);
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.word(Some("van"), "w1").unwrap_err();
    assert_eq!(unsure(), [true]);
    *chat.rec.refusal.lock().unwrap() = None;
    chat.word(Some("van"), "w2").unwrap();
    assert!(unsure().is_empty());
    chat.end();
}

/// The sense sent the answer and can't tell whether it arrived.
#[test]
fn an_answer_with_an_unconfirmed_receipt_may_have_arrived() {
    let chat = Chat::whose_turns(0, |req, _| match req.text.contains("shed") {
        true => TurnReply::Text("Yes, it's open.".into()),
        false => TurnReply::Silent,
    });
    let left = || -> Vec<_> {
        let left = chat.rig.host.unanswered("chat-dm", "c1");
        left.into_iter().map(|m| (m.text, m.unsure)).collect()
    };
    chat.rec.unconfirmed.store(true, Ordering::SeqCst);
    chat.in_main("shed", "is the shed open?");
    chat.gate.wait_reached(1);
    chat.end_turn();
    chat.in_thread("van", "root", "ask Theo about the van");
    chat.gate.wait_reached(2);
    let unsure = ("is the shed open?".to_string(), true);
    let van = |unsure| ("ask Theo about the van".to_string(), unsure);
    assert_eq!(left(), [unsure.clone(), van(false)]);
    chat.word(Some("van"), "w1").unwrap();
    assert_eq!(left(), [unsure, van(true)]);
    chat.end();
}

/// Every turn is busy, so the chat waits. What the agent sends there meanwhile, from elsewhere,
/// was written without having read the message.
#[test]
fn what_was_sent_while_a_message_waited_for_its_turn_is_no_word_to_it() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |_, _| {
        held.pass();
        TurnReply::Silent
    });
    let rig = rig_with(runner, |c| (c.max_queued_turns, c.settle_ms) = (1, 0));
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
    assert!(client.wait_connected(T));
    let busy = inbound("chat-dm", "c2", "bob-ext", "busy", "a long job");
    client.send_inbound(&busy).unwrap();
    gate.wait_reached(1);
    let chat = Chat {
        rig,
        client,
        rec,
        gate,
    };
    chat.in_main("shed", "is the shed open?");
    chat.word(None, "w1").unwrap();
    chat.gate.release();
    chat.gate.wait_reached(2);
    assert_eq!(chat.left(), ["shed"]);
    chat.word(None, "w2").unwrap();
    assert!(chat.left().is_empty());
    chat.end();
}

/// Another copy of the agent, which answered the messages under these keys.
#[derive(Default)]
struct Answered(Mutex<Vec<String>>);

impl Copies for Answered {
    fn alone(&self) -> bool {
        false
    }
    fn done(&self, key: &str, _: &str) -> bool {
        self.0.lock().unwrap().iter().any(|done| done == key)
    }
    fn given(&self, _: &str) -> Say {
        Say::Act
    }
    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        Say::Act
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

/// Dana's iMessage chat, which every copy of the agent hears.
struct Shared {
    rig: Rig,
    client: SenseClient,
    rec: Arc<Recorder>,
}

impl Shared {
    fn new(settle_ms: u64, runner: Arc<dyn TurnRunner>, other: Arc<dyn Copies>) -> Self {
        let rig = rig_with(runner, |c| {
            c.settle_ms = settle_ms;
            let transports = vec![TransportBinding {
                transport: "imessage".into(),
                trust_ceiling: Trust::Family,
            }];
            let sense = SenseBinding::new("imessage", "tok-im", transports, true);
            c.senses.push(sense);
        });
        rig.host.set_copies(other);
        let (client, rec) = connect(&rig.host, "imessage", "tok-im", chat_caps());
        assert!(client.wait_connected(T));
        Self { rig, client, rec }
    }

    fn send(&self, id: &str, text: &str, is_group: bool) {
        let mut said = inbound("imessage", "c1", "dana-ext", id, text);
        said.transport_meta = json!({"message_id": id, "is_group": is_group});
        self.client.send_inbound(&said).unwrap();
    }

    fn left(&self) -> Vec<String> {
        let left = self.rig.host.unanswered("imessage", "c1");
        left.into_iter().filter_map(|m| m.message_id).collect()
    }
}

/// In a group, a burst can open with a message that isn't for the agent, so isn't listed.
#[test]
fn a_burst_another_copy_answered_is_not_left_here() {
    for is_group in [false, true] {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let runner = FnRunner::new(move |_, _| {
            held.pass();
            TurnReply::Text("Yes.".into())
        });
        let chat = Shared::new(BURST_MS, runner, Arc::new(crate::relay::AnswersFirst));
        chat.send("first", "nice photos!", is_group);
        chat.send("more", "testagent, is it done?", is_group);
        gate.wait_reached(1);
        match is_group {
            true => assert_eq!(chat.left(), ["more"]),
            false => assert_eq!(chat.left(), ["first", "more"]),
        }
        gate.release();
        assert!(chat.rig.host.wait_idle(T));
        assert!(chat.rec.texts().is_empty());
        chat.send("next", "testagent, and now?", is_group);
        gate.wait_reached(2);
        assert_eq!(chat.left(), ["next"]);
        gate.release();
        assert!(chat.rig.host.wait_idle(T));
        chat.client.shutdown();
    }
}

#[test]
fn a_message_that_failed_here_is_not_left_once_another_copy_answers_it() {
    let gate = Arc::new(Gate::default());
    let (held, failed) = (gate.clone(), AtomicBool::new(false));
    let runner = FnRunner::new(move |_, _| {
        held.pass();
        if failed.swap(true, Ordering::SeqCst) {
            return TurnReply::Silent;
        }
        TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: "the line dropped".into(),
        }
    });
    let other = Arc::new(Answered::default());
    let chat = Shared::new(0, runner, other.clone());
    chat.send("first", "is it done?", false);
    gate.wait_reached(1);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    let first = "imessage:imessage:first";
    chat.rig.store.fail_turn(first, "gave up", 0).unwrap();
    chat.send("next", "is it done?", false);
    gate.wait_reached(2);
    assert_eq!(chat.left(), ["first", "next"]);
    other.0.lock().unwrap().push(first.into());
    // Judging the next message, this copy hears of it.
    chat.send("last", "is it done?", false);
    wait_for("the answered one to go", || chat.left() == ["next"]);
    (0..2).for_each(|_| gate.release());
    assert!(chat.rig.host.wait_idle(T));
    chat.client.shutdown();
}

#[test]
fn a_tapback_is_a_word_only_to_the_message_it_is_on() {
    let chat = Chat::new(0);
    chat.in_main("van", "the van is booked");
    chat.gate.wait_reached(1);
    chat.heart("another");
    assert_eq!(chat.left(), ["van"]);
    chat.heart("van");
    assert!(chat.left().is_empty());
    chat.end();
}

/// A thought in two messages opens one turn, so a heart on the newest, or a reply to it, is a word
/// to both.
#[test]
fn a_word_to_one_message_of_a_burst_is_a_word_to_all_of_it() {
    for tapback in [true, false] {
        let chat = Chat::new(BURST_MS);
        chat.in_main("thanks", "thanks!");
        chat.in_main("bye", "see you tomorrow");
        chat.gate.wait_reached(1);
        assert_eq!(chat.left(), ["thanks", "bye"]);
        match tapback {
            true => chat.heart("bye"),
            false => chat.word(Some("bye"), "w1").unwrap(),
        }
        assert!(chat.left().is_empty());
        chat.end();
    }
}

/// In a group only the message for the agent is listed. A heart on what the same person wrote right
/// after it is a word to it too.
#[test]
fn in_a_group_a_heart_on_the_end_of_a_thought_is_a_word_to_the_message_for_me() {
    let chat = Chat::new(BURST_MS);
    let group = |said: &mut InboundParams| said.transport_meta["is_group"] = json!(true);
    chat.send("m1", "testagent, thanks for the photos!", group);
    chat.send("m2", "see you tomorrow", group);
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["m1"]);
    chat.heart("m2");
    assert!(chat.left().is_empty());
    chat.end();
}

/// A sense that was away brings two messages at once that were written two hours apart. A heart on
/// the later isn't a word to the question before it.
#[test]
fn a_heart_leaves_an_earlier_question_that_came_late_with_it() {
    let chat = Chat::new(BURST_MS);
    let nine = 1_800_000_000_000;
    let at = |sent_at| move |said: &mut InboundParams| said.sent_at = sent_at;
    chat.send("van", "can you book the van?", at(nine));
    chat.send("photo", "haha, love that photo", at(nine + 7_200_000));
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["van", "photo"]);
    chat.heart("photo");
    assert_eq!(chat.left(), ["van"]);
    chat.end();
}

/// Journals a message an earlier run took in at `at_ms` and no turn read.
fn came_before(rig: &Rig, id: &str, text: &str, at_ms: u64) {
    let key = format!("chat:chat-dm:{id}");
    let payload = json!({
        "sense_id": "chat", "key": key, "params": message(id, text), "bound_approval": null,
    });
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: &key,
        payload: &payload,
    };
    rig.store.record_inbound(&event, at_ms).unwrap();
}

/// The daemon stopped with a message still waiting for its turn. What was sent meanwhile can't have
/// been about it.
#[test]
fn after_a_restart_what_was_sent_before_a_message_was_read_is_no_word_to_it() {
    let earlier_run = |rig: &Rig| {
        came_before(rig, "van", "can you ask Theo about the van?", 1);
        crate::delivery::stuck_answer(rig, "tool:send_message:w0", 2);
        let receipt = json!({"external_message_id": "e0", "delivered_at": 2});
        let sent = rig
            .store
            .record_receipt("tool:send_message:w0", &receipt, 2);
        sent.unwrap();
    };
    let chat = Chat::after(0, |_, _| TurnReply::Silent, earlier_run);
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["van"]);
    chat.end();
}

/// Two messages written 20 seconds apart open one turn again after a restart. They were never one
/// thought, so a heart on the later leaves the earlier.
#[test]
fn a_heart_leaves_an_earlier_question_a_restart_put_in_the_same_turn() {
    let earlier_run = |rig: &Rig| {
        came_before(rig, "van", "can you ask Theo about the van?", 1);
        came_before(rig, "photo", "haha, love that photo", 20_001);
        let key = |id: &str| format!("chat:chat-dm:{id}");
        let joined = rig.store.join_turn(&key("van"), &key("photo"), 20_002);
        joined.unwrap();
    };
    let chat = Chat::after(BURST_MS, |_, _| TurnReply::Silent, earlier_run);
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["van", "photo"]);
    chat.heart("photo");
    assert_eq!(chat.left(), ["van"]);
    chat.end();
}

/// What the agent was already writing can't answer a message it hadn't read.
#[test]
fn an_answer_on_its_way_out_is_no_word_to_a_message_it_never_read() {
    let chat = Chat::whose_turns(0, |req, _| match req.text.contains("train") {
        true => TurnReply::Text("At nine.".into()),
        false => TurnReply::Silent,
    });
    chat.in_main("train", "when is the train?");
    chat.gate.wait_reached(1);
    chat.in_main("theo", "ask Theo if it suits him too");
    chat.gate.release();
    chat.gate.wait_reached(2);
    assert_eq!(chat.left(), ["theo"]);
    chat.word(None, "w1").unwrap();
    assert!(chat.left().is_empty());
    chat.end();
}

/// The person saw a fragment, and the empty message that ends its stream says nothing.
#[test]
fn a_reply_that_broke_off_is_no_word() {
    let chat = Chat::whose_turns(0, |req, say| {
        if !req.text.contains("shed") {
            return TurnReply::Silent;
        }
        say("Let me ch");
        TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: "the line dropped".into(),
        }
    });
    chat.in_main("shed", "is the shed open?");
    chat.gate.wait_reached(1);
    chat.end_turn();
    chat.in_main("next", "and the hose?");
    chat.gate.wait_reached(2);
    assert!(chat.left().contains(&"shed".into()));
    chat.end();
}

/// A burst written in two places is answered in the main chat, so its thread has had no word.
#[test]
fn the_answer_to_a_burst_from_two_places_leaves_the_thread_unanswered() {
    let chat = Chat::whose_turns(BURST_MS, |req, _| match req.text.contains("shed") {
        true => TurnReply::Text("Yes, it's open.".into()),
        false => TurnReply::Silent,
    });
    chat.in_thread("van", "root", "ask Theo if the van suits him");
    chat.in_main("shed", "is the shed open?");
    chat.gate.wait_reached(1);
    assert_eq!(chat.left(), ["van", "shed"]);
    chat.end_turn();
    chat.in_main("next", "and the hose?");
    chat.gate.wait_reached(2);
    assert_eq!(chat.left(), ["van", "next"]);
    chat.end();
}

/// A send the sense was too busy for is tried again under the same key. What it says was written
/// before the message that came in between.
#[test]
fn an_answer_sent_again_is_no_word_to_a_message_that_came_between_the_tries() {
    let chat = Chat::whose_turns(0, |req, _| match req.text.contains("train") {
        true => TurnReply::Text("At nine.".into()),
        false => TurnReply::Silent,
    });
    *chat.rec.refusal.lock().unwrap() = Some(RpcError::new(code::RETRYABLE, "busy"));
    chat.in_main("train", "when is the train?");
    chat.gate.wait_reached(1);
    chat.gate.release();
    wait_for("the refused try", || chat.rec.texts().len() == 1);
    chat.in_main("theo", "ask Theo if it suits him too");
    *chat.rec.refusal.lock().unwrap() = None;
    chat.gate.wait_reached(2);
    assert!(chat.rec.texts().len() > 1);
    assert_eq!(chat.left(), ["theo"]);
    chat.end();
}

/// A message that joined a running turn had its word there. The turn then failed and both of its
/// messages run again, which doesn't make the word any less theirs.
#[test]
fn a_message_that_runs_again_keeps_the_word_it_had() {
    let (read, next) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (reading, asking) = (read.clone(), next.clone());
    let failed = AtomicBool::new(false);
    let chat = Chat::whose_turns(0, move |req, _| {
        if req.text.contains("hose") {
            asking.pass();
        }
        if failed.swap(true, Ordering::SeqCst) {
            return TurnReply::Silent;
        }
        assert_eq!(req.cancel.take_steering().len(), 1);
        reading.pass();
        TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: "the line dropped".into(),
        }
    });
    chat.in_main("shed", "is the shed open?");
    chat.gate.wait_reached(1);
    chat.in_main("lock", "and is it locked?");
    chat.gate.release();
    read.wait_reached(1);
    chat.word(None, "w1").unwrap();
    assert!(chat.left().is_empty());
    read.release();
    assert!(chat.rig.host.wait_idle(T));

    // Both messages and the one after them pass freely.
    (0..3).for_each(|_| chat.gate.release());
    chat.client.shutdown();
    let (client, _rec) = connect(&chat.rig.host, "chat", "tok-chat", chat_caps());
    assert!(client.wait_connected(T));
    wait_for("both messages to run again", || {
        ["shed", "lock"].iter().all(|id| {
            let turn = chat.rig.store.turn_attempt(&format!("chat:chat-dm:{id}"));
            turn.unwrap().unwrap().status == TurnStatus::Completed
        })
    });
    client
        .send_inbound(&message("next", "where is the hose?"))
        .unwrap();
    next.wait_reached(1);
    let left = chat.rig.host.unanswered("chat-dm", "c1");
    let left: Vec<_> = left.into_iter().filter_map(|m| m.message_id).collect();
    assert_eq!(left, ["next"]);
    next.release();
    assert!(chat.rig.host.wait_idle(T));
    client.shutdown();
}

/// Its first turn stands still until it is given up on. The next waits at the gate.
struct DiesOnce {
    ran: AtomicBool,
    again: Gate,
}

impl TurnRunner for DiesOnce {
    fn run(&self, _: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        if self.ran.swap(true, Ordering::SeqCst) {
            self.again.pass();
        } else {
            std::thread::sleep(T);
        }
        TurnReply::Silent
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}

#[test]
fn a_turn_that_dies_and_goes_on_left_nothing_behind() {
    let runner = Arc::new(DiesOnce {
        ran: false.into(),
        again: Gate::default(),
    });
    // 10 s: Claude 12-29, ouroboros#5098. Healthy turns stood still for up to 6 s on a busy Windows
    // machine; measured.
    let rig = rig_with(runner.clone(), |c| c.ready_stall_ms = 10_000);
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&message("shed", "is the shed open?"))
        .unwrap();
    runner.again.wait_reached(1);
    let left = rig.host.unanswered("chat-dm", "c1");
    let left: Vec<_> = left.iter().map(|m| (&*m.text, m.carried)).collect();
    assert_eq!(left, [("is the shed open?", false)]);
    runner.again.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// The turn that tells them of the refusal, and the next of theirs, would be refused for its words
/// too (ouroboros#5586).
#[test]
fn a_refused_message_is_listed_without_its_words() {
    let chat = Chat::whose_turns(0, |req, _| match req.text.contains("SECRET") {
        true => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
        false => TurnReply::Silent,
    });
    let listed = || {
        let left = chat.rig.host.unanswered("chat-dm", "c1");
        let named = left.into_iter().map(|m| (m.message_id.unwrap(), m.text));
        named.collect::<Vec<_>>()
    };
    let gone = "[words left out: the model refused the turn on this message]";
    chat.in_main("m1", "the SECRET");
    chat.gate.wait_reached(1);
    assert_eq!(listed(), [("m1".into(), "the SECRET".into())]);
    chat.gate.release();
    chat.gate.wait_reached(2);
    assert_eq!(listed(), [("m1".into(), gone.into())]);
    chat.end();
}
