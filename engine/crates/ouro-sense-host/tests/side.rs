//! One message gets one answer, however long its turn takes. Older versions answered it from a side
//! turn as well; what one of those left in the journal is still read.

use crate::common::*;
use ouro_arc::{InboundEvent, SideEffectAttempt};
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::runner::{REFUSAL_REPLY, TurnReply, TurnRequest};
use ouro_sense_sdk::{
    Capabilities, DELIVERY_UNCONFIRMED, InboundParams, RpcError, SenseClient, code, method,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A chat whose turns do what the test says.
struct Chat {
    rig: Rig,
    clock: Arc<ManualClock>,
    client: SenseClient,
    rec: Arc<Recorder>,
    runner: Arc<FnRunner>,
}

/// Only a sense whose people type was answered from the side.
fn typing() -> Capabilities {
    Capabilities {
        typing: true,
        ..text_caps()
    }
}

impl Chat {
    fn new(
        turn: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        Self::with_caps(typing(), turn)
    }

    fn with_caps(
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

    /// The words the host said arrived in the chat.
    fn arrived(&self) -> Vec<String> {
        let told = self.runner.arrived.lock().unwrap();
        told.iter().map(|(_, said)| said.text.clone()).collect()
    }

    fn send(&self, from: &str, key: &str, text: &str) {
        let p: InboundParams = inbound("chat-dm", "c1", from, key, text);
        self.client.send_inbound(&p).unwrap();
    }

    fn nora(&self, key: &str, text: &str) {
        self.send("alice-ext", key, text);
    }

    /// An hour passes, a minute at a time, and the host gets to look at the clock.
    fn an_hour(&self) {
        for _ in 0..60 {
            self.clock.advance(60_000);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// What a side turn of an older version did about Nora's first message: it noted that it
    /// answers it, and sent "side: 1".
    fn side_said(&self) -> Result<(), String> {
        let side = format!("side:{FIRST}");
        self.rig.store.answer_beside(&side, FIRST, 1).unwrap();
        let sent = self.rig.host.send_proactive("chat", "c1", "side: 1", &side);
        sent.map(|_| ())
    }

    /// Lets every turn go: what a busy one never read runs as a turn of its own.
    fn end(self, gate: &Gate) {
        (0..9).for_each(|_| gate.release());
        assert!(self.rig.host.wait_idle(T));
        assert_eq!(self.rig.host.idle_counts(), (0, 0), "a slot was kept");
        self.client.shutdown();
    }
}

/// She got two answers, seconds apart, because a second turn answered beside the one that had her
/// message (ouroboros#5463).
#[test]
fn one_message_gets_one_answer_however_long_its_turn_takes() {
    check_one_answer(None);
    check_one_answer(Some("private"));
}

fn check_one_answer(thread: Option<&'static str>) {
    let (gate, asked) = (Arc::new(Gate::default()), Arc::new(Mutex::new(0)));
    let (busy, turns) = (gate.clone(), asked.clone());
    let caps = Capabilities {
        threading: thread.is_some(),
        ..typing()
    };
    let chat = Chat::with_caps(caps, move |req, _| {
        if let Some(id) = thread {
            assert_eq!(
                req.reply_to.as_ref().unwrap().arguments()["conversation_id"],
                format!("chat:c1#{id}")
            );
        }
        *turns.lock().unwrap() += 1;
        busy.pass();
        TurnReply::Text("At two.".into())
    });
    let mut ask = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    ask.thread_id = thread.map(str::to_owned);
    chat.client.send_inbound(&ask).unwrap();
    gate.wait_reached(1);
    chat.an_hour();
    assert_eq!(*asked.lock().unwrap(), 1);
    assert_eq!(chat.rec.texts(), [""; 0]);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(chat.rec.texts(), ["At two."]);
    assert_eq!(
        chat.rec.outbound.lock().unwrap()[0].thread_id.as_deref(),
        thread
    );
    assert_eq!(*asked.lock().unwrap(), 1);
    chat.end(&gate);
}

/// Doctor reads this from status, or it would call a turn at work that only waits for a sign-in.
#[test]
fn status_says_when_a_turn_only_waits() {
    let (gate, out) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, wait) = (gate.clone(), out.clone());
    let chat = Chat::new(move |req, _| {
        let waits = req.cancel.waiting();
        wait.pass();
        drop(waits);
        busy.pass();
        TurnReply::Silent
    });
    let waits = || chat.rig.host.active_turns_snapshot()[0].waits;
    chat.nora("k1", "what time's the van?");
    out.wait_reached(1);
    assert!(waits());
    out.release();
    gate.wait_reached(1);
    assert!(!waits());
    chat.end(&gate);
}

#[test]
fn status_names_the_messages_the_recovery_model_is_reading() {
    for follow_up in [false, true] {
        let (gate, recovery) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (busy, recovering) = (gate.clone(), recovery.clone());
        let runner = FnRunner::new(move |req, _| {
            if req.clean_context {
                assert!(req.text.contains("> make the album"), "{}", req.text);
                assert_eq!(
                    req.text.contains("> what time's the van?"),
                    follow_up,
                    "{}",
                    req.text
                );
                recovering.pass();
                return TurnReply::Text("At two.".into());
            }
            busy.pass();
            assert_eq!(req.cancel.take_steering().len(), usize::from(follow_up));
            TurnReply::Failed {
                retryable: true,
                outage: false,
                detail: "the turn stood still for 180 seconds".into(),
            }
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock, runner, |c| {
            c.settle_ms = 0;
            c.max_turn_attempts = 1;
            c.outage_replay.tick = None;
        });
        let (client, _) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        client
            .send_inbound(&inbound(
                "chat-dm",
                "c1",
                "alice-ext",
                "k1",
                "make the album",
            ))
            .unwrap();
        gate.wait_reached(1);
        assert!(
            rig.host.active_turns_snapshot()[0]
                .recovery_reads
                .is_empty()
        );
        if follow_up {
            client
                .send_inbound(&inbound(
                    "chat-dm",
                    "c1",
                    "alice-ext",
                    "k2",
                    "what time's the van?",
                ))
                .unwrap();
        }
        gate.release();
        recovery.wait_reached(1);
        let turn = rig.host.active_turns_snapshot().remove(0);
        assert!(turn.steerable);
        let expected = if follow_up {
            vec![FIRST, "chat:chat-dm:k2"]
        } else {
            vec![FIRST]
        };
        assert_eq!(turn.recovery_reads, expected);
        recovery.release();
        assert!(rig.host.wait_idle(T));
        assert!(rig.host.active_turns_snapshot().is_empty());
        client.shutdown();
    }
}

/// Hers joins the turn that is already hers, and Bob's gets the next one. Nothing is lost, and each
/// is read once.
#[test]
fn what_comes_while_a_turn_runs_is_read_once() {
    let (gate, heard) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
    let (busy, hears) = (gate.clone(), heard.clone());
    let chat = Chat::new(move |req, _| {
        busy.pass();
        let mut read = vec![req.text.clone()];
        read.extend(req.cancel.take_steering());
        let mut heard = hears.lock().unwrap();
        heard.push(read.join("\n"));
        TurnReply::Text(format!("answer {}", heard.len()))
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.nora("k2", "what time's the van?");
    chat.send("bob-ext", "k3", "is the cake here?");
    chat.an_hour();
    assert_eq!(chat.rec.texts(), [""; 0]);
    gate.release();
    gate.wait_reached(2);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(chat.rec.texts(), ["answer 1", "answer 2"]);
    let heard = heard.lock().unwrap().clone();
    let read = |words: &str| heard.iter().map(|h| h.contains(words)).collect::<Vec<_>>();
    assert_eq!(read("make the album"), [true, false], "{heard:?}");
    assert_eq!(read("what time's the van?"), [true, false], "{heard:?}");
    assert_eq!(read("is the cake here?"), [false, true], "{heard:?}");
    chat.end(&gate);
}

/// What a turn that failed had read meanwhile was counted as answered by the turn that recovers,
/// which was told only what the failed one opened with.
#[test]
fn what_a_failed_turn_had_read_is_answered_too() {
    let (gate, heard) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
    let (busy, hears) = (gate.clone(), heard.clone());
    let chat = Chat::new(move |req, _| {
        if !req.clean_context {
            busy.pass();
            assert_eq!(req.cancel.take_steering().len(), 2);
            return broke();
        }
        hears.lock().unwrap().push(req.text.clone());
        TurnReply::Text("The album's made, and the van is at two.".into())
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.nora("k2", "what time's the van?");
    let mut threaded = inbound("chat-dm", "c1", "alice-ext", "k3", "and who drives?");
    threaded.transport_meta = json!({"message_id": "m3", "reply_to": {"message_id": "m0"}});
    chat.client.send_inbound(&threaded).unwrap();
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    let heard = heard.lock().unwrap().clone();
    assert_eq!(heard.len(), 1, "{heard:?}");
    let told = [
        "The message, as they wrote it:\n> make the album\n",
        "That turn had also read this, which they wrote while it worked:\n> what time's the van?\n",
    ];
    for told in told {
        assert!(heard[0].contains(told), "{}", heard[0]);
    }
    // Written in another place, so it is answered there.
    let apart = "while it worked:\n[This message's reply_to is not the one this turn opened with";
    assert_eq!(heard[0].matches(apart).count(), 1, "{}", heard[0]);
    assert!(heard[0].contains("> and who drives?\n"), "{}", heard[0]);
    assert_eq!(chat.rec.texts().len(), 1);
    assert_eq!(chat.rig.store.owed_inbound(0).unwrap().len(), 0);
    chat.end(&gate);
}

/// A turn that is given up leaves what it had read to the turn that recovers. Once that has
/// answered with `send_message`, or chosen to leave it there, no later try brings any of it up again.
#[test]
fn what_a_given_up_turn_had_read_is_not_tried_again_once_its_recovery_is_done() {
    for (what, recovered) in [("answered", TurnReply::Sent), ("left", TurnReply::Silent)] {
        let (gate, tries) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
        let (busy, tried) = (gate.clone(), tries.clone());
        let runner = FnRunner::new(move |req, _| {
            if req.text.contains("[harness: owed]") {
                tried.lock().unwrap().push(req.text.clone());
                return TurnReply::Text("Again: at two.".into());
            }
            if req.clean_context {
                assert!(req.text.contains("> what time's the van?"), "{}", req.text);
                return recovered.clone();
            }
            busy.pass();
            assert_eq!(req.cancel.take_steering().len(), 1);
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
        for (key, text) in [("k1", "make the album"), ("k2", "what time's the van?")] {
            let said = inbound("chat-dm", "c1", "alice-ext", key, text);
            client.send_inbound(&said).unwrap();
            gate.wait_reached(1);
        }
        gate.release();
        assert!(rig.host.wait_idle(T));
        for _ in 0..90 {
            clock.advance(60_000);
            rig.host.poll_outage_replays();
            assert!(rig.host.wait_idle(T));
        }
        assert_eq!(tries.lock().unwrap().len(), 0, "{what}: {tries:?}");
        assert!(rec.texts().is_empty(), "{what}: {:?}", rec.texts());
        client.shutdown();
    }
}

/// When a turn's own message lands, beside the one that comes while it works.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wrote {
    Before,
    /// It set out first, and lands before the turn has read what came meanwhile.
    AsItCame,
    /// The turn had read it.
    After,
}

/// "On it" answers nothing the turn read, before or after it said so. If that turn then fails, and
/// nothing recovers it, all of it is still owed.
#[test]
fn all_a_turn_read_is_still_owed_when_it_fails_after_a_note() {
    for (outage, retryable) in [(true, true), (false, true), (false, false)] {
        for wrote in [Wrote::Before, Wrote::AsItCame, Wrote::After] {
            let gate = Arc::new(Gate::default());
            let busy = gate.clone();
            let runner = FnRunner::new(move |req, _| {
                if !req.clean_context {
                    busy.pass();
                    assert_eq!(req.cancel.take_steering().len(), 1);
                    busy.pass();
                }
                TurnReply::Failed {
                    retryable,
                    outage,
                    detail: "HTTP 500".into(),
                }
            });
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let rig = rig_on(clock, runner.clone(), |c| {
                c.settle_ms = 0;
                c.max_turn_attempts = 1;
                c.outage_replay.tick = None;
            });
            let (client, _rec) = connect(&rig.host, "chat", "tok-chat", typing());
            assert!(client.wait_connected(T));
            let say = |key: &str, text: &str| {
                let said = inbound("chat-dm", "c1", "alice-ext", key, text);
                client.send_inbound(&said).unwrap();
            };
            let lands = || {
                runner
                    .wrote
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                rig.host.turn_wrote("chat-dm:c1");
            };
            say("k1", "make the album");
            gate.wait_reached(1);
            if wrote == Wrote::Before {
                lands();
            }
            say("k2", "what time's the van?");
            if wrote == Wrote::AsItCame {
                lands();
            }
            gate.release();
            gate.wait_reached(2);
            if wrote == Wrote::After {
                lands();
            }
            gate.release();
            assert!(rig.host.wait_idle(T));
            let owed = rig.store.owed_inbound(0).unwrap();
            let owed: Vec<_> = owed
                .iter()
                .flat_map(|chat| &chat.messages)
                .map(|m| m.inbound_key.clone())
                .collect();
            let both = ["chat:chat-dm:k1", "chat:chat-dm:k2"];
            assert_eq!(
                owed, both,
                "outage {outage}, retryable {retryable}, {wrote:?}"
            );
            client.shutdown();
        }
    }
}

/// The host's own words answer nothing the agent was asked.
#[test]
fn only_the_agents_words_are_told_as_arrived() {
    let chat = Chat::new(|req, _| match req.text.contains("van") {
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

/// The key of Nora's first message.
const FIRST: &str = "chat:chat-dm:k1";

/// A chat whose own turns wait at `gate` and then fail, unless a message says "fine". The turn
/// that recovers is told what `briefs` keeps, and says `recovered`.
fn failing(gate: &Arc<Gate>, briefs: &Arc<Mutex<Vec<String>>>, recovered: TurnReply) -> Chat {
    let (gate, briefs) = (gate.clone(), briefs.clone());
    Chat::new(move |req, _| {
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
    chat.side_said().unwrap();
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
    chat.side_said().unwrap();
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    let briefs = briefs.lock().unwrap().join("\n");
    assert!(briefs.contains("It told them \"side: 1\"."), "{briefs}");
    assert!(!briefs.contains("nothing was sent"), "{briefs}");
    assert_eq!(chat.rec.texts(), ["side: 1"]);
    chat.end(&gate);
}

/// The first releases with side turns noted nowhere which messages one answered (ouroboros#4048):
/// it was named after the first it took, its later sends after that and the time, and a message it
/// took came in again naming it.
#[test]
fn a_recovery_turn_reads_a_side_answer_nobody_noted() {
    let other = "chat:chat-dm:k0";
    for (side, took, reads) in [
        (format!("side:{FIRST}"), None, true),
        (format!("side:{FIRST}@1700000000000"), None, true),
        (format!("side:back:{FIRST}@1700000000000"), None, true),
        (format!("side:{other}"), Some(format!("side:{other}")), true),
        (
            format!("side:{other}@1700000000000"),
            Some(format!("side:{other}")),
            true,
        ),
        (format!("side:{other}"), None, false),
        (format!("side:{FIRST}@x1"), None, false),
    ] {
        let (gate, briefs) = (Arc::new(Gate::default()), Arc::default());
        let chat = failing(&gate, &briefs, TurnReply::Silent);
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        if let Some(took) = took {
            let back = format!("back:{FIRST}");
            let payload = json!({"sense_id": "chat", "key": back, "side_turn": took});
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: &back,
                payload: &payload,
            };
            chat.rig.store.record_inbound(&event, 1).unwrap();
        }
        let host = &chat.rig.host;
        host.send_proactive("chat", "c1", "side: 1", &side).unwrap();
        gate.release();
        assert!(chat.rig.host.wait_idle(T));
        let briefs = briefs.lock().unwrap().join("\n");
        let told = briefs.contains("It told them \"side: 1\".");
        assert_eq!(told, reads, "{side}: {briefs}");
        chat.end(&gate);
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
    chat.side_said().unwrap_err();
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
    chat.side_said().unwrap();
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

/// The daemon stops while a side turn is on a message, for the new version to start: that answers
/// it once, beside whatever the busy turn was on, and knows it can't tell what the side turn did.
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
    let album = inbound("chat-dm", "c1", "alice-ext", "k1", "make the album");
    for (key, said, side_turn) in [
        (FIRST.to_string(), &album, Value::Null),
        (own.to_string(), &said, Value::Null),
        (format!("back:{own}"), &said, json!(format!("side:{own}"))),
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
    let asked = asked.lock().unwrap().join("\n");
    assert_eq!(asked.matches("make the album").count(), 1, "{asked}");
    assert!(asked.contains("What it did can't be known"), "{asked}");
    assert_eq!(asked.matches("what time's the van?").count(), 1, "{asked}");
    client.shutdown();
}

/// A service can take a message without saying it delivered it, and the turn that gets the question
/// back was told that it had arrived (ouroboros#4048).
#[test]
fn a_message_handed_back_says_whether_the_side_answer_is_known_to_have_arrived() {
    for (delivered_at, says) in [
        (1, "It told them \"At two.\"."),
        (
            DELIVERY_UNCONFIRMED,
            "It wrote \"At two.\", which may have arrived",
        ),
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let heard = asked.clone();
        let runner = FnRunner::new(move |req, _| {
            heard.lock().unwrap().push(req.text.clone());
            TurnReply::Silent
        });
        let rig = rig_with(runner, |_| {});
        let side = format!("side:{FIRST}");
        let sent = SideEffectAttempt {
            idempotency_key: &side,
            action: method::OUTBOUND,
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        let words = json!({"transport": "chat-dm", "conversation_id": "c1", "text": "At two."});
        let store = &rig.store;
        (store.begin_side_effect_with_payload(&sent, &words, None, 1)).unwrap();
        let receipt = json!({"external_message_id": "e1", "delivered_at": delivered_at});
        store.record_receipt(&side, &receipt, 1).unwrap();
        let back = format!("back:{FIRST}");
        let said = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
        let payload = json!({
            "sense_id": "chat", "key": back, "params": said, "bound_approval": null,
            "side_turn": side,
        });
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &back,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        let (client, _) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        wait_for("its turn", || !asked.lock().unwrap().is_empty());
        assert!(rig.host.wait_idle(T));
        let asked = asked.lock().unwrap().join("\n");
        assert!(asked.contains(says), "{asked}");
        client.shutdown();
    }
}

/// A side answer is in the chat, or may be though nothing confirmed it. The chat's own turn failed and
/// so did its recovery, so the next try has to hear of it, or it says the same again.
#[test]
fn a_later_try_is_told_of_a_side_answer_and_whether_it_arrived() {
    for (transport, sense, arrives, told) in [
        (
            "chat-dm",
            "chat",
            true,
            "Your side turn wrote to them about it: \"side: 1\"\n",
        ),
        (
            "chat-dm",
            "chat",
            false,
            "Your side turn wrote to them about it: \"side: 1\" (it may not have arrived; if it still \
             matters and you can't tell, say it again)",
        ),
        (
            "imessage",
            "imessage",
            false,
            "\"side: 1\" (it may not have arrived; delivery unconfirmed)",
        ),
    ] {
        let (gate, tries) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
        let (busy, tried) = (gate.clone(), tries.clone());
        let runner = FnRunner::new(move |req, _| {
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
        let (client, rec) = connect(&rig.host, sense, &format!("tok-{sense}"), typing());
        assert!(client.wait_connected(T));
        let from = if sense == "chat" {
            "alice-ext"
        } else {
            "dana-ext"
        };
        let said = inbound(transport, "c1", from, "k1", "what time's the van?");
        client.send_inbound(&said).unwrap();
        gate.wait_reached(1);
        let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
        *rec.refusal.lock().unwrap() = (!arrives).then_some(lost);
        let key = format!("{sense}:{transport}:k1");
        let side = format!("side:{key}");
        let now = 1_800_000_000_000; // an old mark is tidied away
        rig.store.answer_beside(&side, &key, now).unwrap();
        let sent = rig.host.send_proactive(sense, "c1", "side: 1", &side);
        assert_eq!(sent.is_ok(), arrives);
        *rec.refusal.lock().unwrap() = None;
        gate.release();
        assert!(rig.host.wait_idle(T));
        for _ in 0..5 {
            clock.advance(60_000);
            rig.host.poll_outage_replays();
            assert!(rig.host.wait_idle(T));
        }
        let tries = tries.lock().unwrap().clone();
        assert_eq!(tries.len(), 1, "{sense}: it chose to leave it there");
        assert!(tries[0].contains(told), "{}", tries[0]);
        let guess = "Reply NO_REPLY unless you know a question still needs an answer.";
        assert_eq!(
            tries[0].contains(guess),
            sense == "imessage",
            "{}",
            tries[0]
        );
        client.shutdown();
    }
}
