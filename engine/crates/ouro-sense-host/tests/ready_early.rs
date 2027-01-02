//! A chat's turn gets ready while its sender may still be writing, and asks its model once they
//! have been quiet for long enough, with everything they wrote (ouroboros#6491).

use crate::common::*;
use crate::live_steering::{
    AnswersLater, BurstClock, burst_rig, connected, counts, dm, host_events, photo, status,
    typing_caps,
};
use ouro_arc::TurnStatus;
use ouro_core::exec::{CancelToken, Clock, Trust};
use ouro_core::telemetry::{BeforeReady, Late};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::{Copies, Say};
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_host::steer::QUEUE_MODE;
use ouro_sense_sdk::{BargeIn, InboundParams, SenseClient};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Prepare = dyn Fn(&TurnRequest) -> Option<TurnReply> + Send + Sync;

/// What the model was asked with: its words, its pictures, and what came in as it was asked.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    text: String,
    pictures: usize,
    then: Vec<String>,
    attempt: u32,
}

/// A runner that gets ready as the test says, as the engine does before its first request.
struct Readies {
    prepare: Box<Prepare>,
    readied: Mutex<Vec<String>>,
    asked: Mutex<Vec<Asked>>,
    /// What each waited for before it was taken up.
    before: Mutex<Vec<BeforeReady>>,
}

impl TurnRunner for Readies {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        self.readied.lock().unwrap().push(req.text.clone());
        let before = req.cancel.before_ready();
        self.before.lock().unwrap().extend(before);
        if let Some(ended) = (self.prepare)(req) {
            return ended;
        }
        if !req.cancel.may_ask() {
            return TurnReply::Silent;
        }
        self.asked.lock().unwrap().push(Asked {
            text: req.text.clone(),
            pictures: req.media.len(),
            then: req.cancel.take_steering(),
            attempt: req.attempt,
        });
        TurnReply::Text("yes".into())
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}

impl Readies {
    fn late(&self) -> Vec<Option<Late>> {
        let before = self.before.lock().unwrap();
        before.iter().map(|before| before.late).collect()
    }
}

fn readies() -> Arc<Readies> {
    Arc::new(Readies {
        prepare: Box::new(|_| None),
        readied: Mutex::default(),
        asked: Mutex::default(),
        before: Mutex::default(),
    })
}

struct Chat {
    clock: Arc<BurstClock>,
    runner: Arc<Readies>,
    rig: Rig,
    client: SenseClient,
    rec: Arc<Recorder>,
}

impl Chat {
    fn new() -> Self {
        Self::that_readies(|_| None)
    }

    fn that_readies(
        prepare: impl Fn(&TurnRequest) -> Option<TurnReply> + Send + Sync + 'static,
    ) -> Self {
        let runner = Arc::new(Readies {
            prepare: Box::new(prepare),
            readied: Mutex::default(),
            asked: Mutex::default(),
            before: Mutex::default(),
        });
        let clock = Arc::new(BurstClock::new());
        let rig = burst_rig(clock.clone(), runner.clone());
        let (client, rec) = connected(&rig, typing_caps());
        Self {
            clock,
            runner,
            rig,
            client,
            rec,
        }
    }

    fn says(&self, message: &InboundParams) {
        assert!(self.client.send_inbound(message).unwrap().accepted);
    }

    /// Waits until a turn has begun to get ready with exactly `text`.
    fn readies_with(&self, text: &str) {
        wait_for(&format!("a turn that gets ready with {text:?}"), || {
            self.readied().last().is_some_and(|last| last == text)
        });
    }

    fn readied(&self) -> Vec<String> {
        self.runner.readied.lock().unwrap().clone()
    }

    fn asked(&self) -> Vec<Asked> {
        self.runner.asked.lock().unwrap().clone()
    }

    /// They write nothing more, and everything is answered.
    fn goes_quiet(&self) {
        self.clock.settle();
        assert!(self.rig.host.wait_idle(T));
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        self.client.shutdown();
    }
}

fn asked(text: &str) -> Asked {
    Asked {
        text: text.into(),
        pictures: 0,
        then: vec![],
        attempt: 1,
    }
}

const ONE: &str = "chat:chat-dm:k1";

#[test]
fn a_turn_gets_ready_before_its_sender_is_done_and_asks_once_with_all_they_wrote() {
    let chat = Chat::new();
    chat.says(&dm("k1", "one"));
    chat.readies_with("one");
    let since = || chat.rig.host.active_turns_snapshot()[0].started_ms;
    let first = since();
    chat.clock.wall.advance(2_000);
    chat.says(&dm("k2", "two"));
    chat.readies_with("one\ntwo");
    chat.says(&dm("k3", "three"));
    chat.readies_with("one\ntwo\nthree");
    assert_eq!(chat.asked(), [], "they may still be writing");
    assert_eq!(since(), first, "they have waited since their first message");
    chat.goes_quiet();
    // However often it got ready, that was one attempt.
    assert_eq!(chat.asked(), [asked("one\ntwo\nthree")]);
    assert_eq!(chat.rec.texts(), ["yes"]);
    for key in ["k1", "k2", "k3"] {
        let key = format!("chat:chat-dm:{key}");
        assert_eq!(status(&chat.rig, &key), Some(TurnStatus::Completed));
    }
}

#[test]
fn pictures_edits_and_threads_sent_meanwhile_are_in_the_first_request() {
    let chat = Chat::new();
    let about = |mut message: InboundParams, meta| {
        message.transport_meta = meta;
        message
    };
    chat.says(&about(dm("k1", "this one"), json!({"message_id": "m1"})));
    chat.readies_with("this one");
    let menu = photo(&chat.rig, "k2", "the menu");
    chat.says(&about(menu, json!({"message_id": "m2"})));
    let edit = json!({"message_id": "m3", "edited": true});
    chat.says(&about(dm("k3", "that one"), edit));
    let thread = json!({"message_id": "m4", "reply_to": {"message_id": "a1"}});
    chat.says(&about(dm("k4", "and here"), thread));
    chat.goes_quiet();
    let all = chat.asked();
    let [first] = all.as_slice() else {
        panic!("one request: {all:?}");
    };
    assert_eq!((first.pictures, first.then.len()), (1, 0), "{first:?}");
    for part in [
        "[message m1, ",
        "]\nthis one\n[message m2, ",
        "]\nthe menu\n[message m3, edited, ",
        "]\nthat one\n[message m4, replying to message a1",
        "\"k2.png\"",
        "]\nand here\n",
    ] {
        assert_eq!(first.text.matches(part).count(), 1, "{part}: {first:?}");
    }
    assert_eq!(chat.rec.texts().len(), 1);
}

/// What they write once they had been quiet long enough goes to the turn as it is, which has no
/// reason to start again, but it still waits until they are quiet.
#[test]
fn a_message_after_the_quiet_joins_a_turn_that_is_still_getting_ready() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let chat = Chat::that_readies(move |_| {
        held.pass();
        None
    });
    chat.says(&dm("k1", "one"));
    gate.wait_reached(1);
    chat.clock.settle();
    chat.says(&dm("k2", "two"));
    gate.release();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(chat.asked(), [], "they wrote only just now");
    chat.goes_quiet();
    let then = vec!["two".to_string()];
    assert_eq!(
        chat.asked(),
        [Asked {
            then,
            ..asked("one")
        }]
    );
    assert_eq!(chat.readied(), ["one"]);
    assert_eq!(chat.rec.texts(), ["yes"]);
}

/// Another session's note reaches the turn it was told it would, whether or not that starts again.
#[test]
fn a_note_from_another_session_reaches_a_turn_that_gets_ready() {
    for more in [false, true] {
        let chat = Chat::new();
        chat.says(&dm("k1", "one"));
        chat.readies_with("one");
        let host = &chat.rig.host;
        // What the daemon asks before it sends a note on.
        let running = host.active_turns_snapshot();
        assert!(running[0].steerable, "{running:?}");
        host.steer_active_turn("chat-dm", "c1", "the build finished")
            .unwrap();
        if more {
            chat.says(&dm("k2", "two"));
            chat.readies_with("one\ntwo");
        }
        chat.goes_quiet();
        let all = chat.asked();
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].then.len(), 1, "{all:?}");
        assert!(all[0].then[0].contains("the build finished"), "{all:?}");
        assert!(host_events(&chat.rig, "steer_undelivered").is_empty());
    }
}

/// Only what it got ready with last counts: a failure to get ready for half of what they wrote is
/// nobody's, and one for all of it is told once, as ever.
#[test]
fn getting_ready_that_fails_counts_only_with_all_they_wrote() {
    for (fails_on, recovers) in [("one", false), ("one\ntwo", true)] {
        let chat = Chat::that_readies(move |req| {
            (req.text == fails_on).then(|| TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "no".into(),
            })
        });
        chat.says(&dm("k1", "one"));
        chat.readies_with("one");
        chat.says(&dm("k2", "two"));
        chat.readies_with("one\ntwo");
        chat.goes_quiet();
        let all = chat.asked();
        assert_eq!((all.len(), chat.rec.texts().len()), (1, 1), "{all:?}");
        let text = &all[0].text;
        assert_eq!(text.contains("[harness: recovery]"), recovers, "{text}");
        assert!(text.contains("one") && text.contains("two"), "{text}");
    }
}

#[test]
fn a_turn_that_dies_getting_ready_is_started_again_with_all_they_wrote() {
    let chat = Chat::that_readies(|req| {
        assert!(req.text != "one", "made to fail");
        None
    });
    chat.says(&dm("k1", "one"));
    chat.readies_with("one");
    chat.says(&dm("k2", "two"));
    chat.goes_quiet();
    assert_eq!(chat.asked(), [asked("one\ntwo")]);
    assert_eq!(chat.rec.texts(), ["yes"]);
}

#[test]
fn a_stop_while_it_gets_ready_ends_what_it_names() {
    let chat = Chat::new();
    let stop = |message: &str| {
        let stop = BargeIn {
            transport: "chat-dm".into(),
            call_id: "c1".into(),
            message: Some(message.into()),
        };
        chat.client.send_barge_in(&stop).unwrap();
    };
    chat.says(&dm("k1", "one"));
    chat.says(&dm("k2", "two"));
    chat.readies_with("one\ntwo");
    stop("k2");
    chat.readies_with("one");
    chat.goes_quiet();
    assert_eq!(chat.asked(), [asked("one")]);

    chat.says(&dm("k3", "three"));
    chat.readies_with("three");
    stop("k3");
    wait_for("the stop", || {
        host_events(&chat.rig, "turn_barged_in").len() == 2
    });
    chat.goes_quiet();
    assert_eq!(chat.rec.texts(), ["yes"], "nothing for what was stopped");
    assert_eq!(
        status(&chat.rig, "chat:chat-dm:k3"),
        Some(TurnStatus::Completed)
    );
}

/// Somebody else in the group gets a turn of their own, and doesn't keep hers waiting.
#[test]
fn another_persons_message_is_no_part_of_the_turn_that_gets_ready() {
    let chat = Chat::new();
    let group = |who: &str, key: &str, text: &str| {
        let mut message = inbound("chat-dm", "g1", who, key, text);
        message.transport_meta = json!({"is_group": true});
        message
    };
    chat.says(&group("alice-ext", "k1", "one"));
    chat.readies_with("one");
    chat.says(&group("bob-ext", "k2", "mine"));
    chat.says(&group("alice-ext", "k3", "two"));
    chat.readies_with("one\ntwo");
    chat.goes_quiet();
    let texts: Vec<_> = chat.asked().into_iter().map(|asked| asked.text).collect();
    assert_eq!(texts, ["one\ntwo", "mine"]);
}

/// A tapback is never talk to gather, so it doesn't start the turn again or end up in it.
#[test]
fn a_reaction_leaves_a_turn_that_gets_ready_alone() {
    let chat = Chat::new();
    chat.says(&dm("k1", "one"));
    chat.readies_with("one");
    let mut loved = dm("k2", "");
    loved.content_blocks = vec![ouro_sense_sdk::ContentBlock::Reaction {
        target_external_id: "earlier".into(),
        name: "loved".into(),
    }];
    chat.says(&loved);
    chat.goes_quiet();
    assert_eq!(
        chat.readied().iter().filter(|text| *text == "one").count(),
        1
    );
    assert_eq!(chat.asked()[0], asked("one"));
}

/// Checks that no try of `key` begins while its sender may still be writing.
fn waits_first(rig: &Rig, key: &str, tries: u32) {
    std::thread::sleep(Duration::from_millis(100));
    let turn = rig.store.turn_attempt(key).unwrap();
    assert_eq!(turn.map(|turn| turn.attempts), Some(tries), "{key}");
}

/// Who wrote it, and what an earlier try did, decide what becomes of these, so all of the burst is
/// gathered first, as it was before turns got ready early.
#[test]
fn a_strangers_burst_and_one_tried_before_are_gathered_first() {
    let clock = Arc::new(BurstClock::new());
    let tried = readies();
    let rig = burst_rig(clock.clone(), tried.clone());
    let now = clock.now_ms();
    // The last run began a turn with both of these, and ended before it asked.
    for (key, text) in [("k1", "one"), ("k2", "two")] {
        let params = dm(key, text);
        let key = format!("chat:chat-dm:{key}");
        let payload =
            json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null});
        let event = ouro_arc::InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, now).unwrap();
    }
    rig.store.begin_turn(ONE, 3, now).unwrap();
    rig.store.join_turn(ONE, "chat:chat-dm:k2", now).unwrap();
    let (client, rec) = connected(&rig, typing_caps());
    wait_for("both to be back", || {
        let turns = rig.host.active_turns_snapshot();
        turns.first().is_some_and(|turn| turn.queued_count == 1)
    });
    waits_first(&rig, ONE, 1);
    clock.settle();
    assert!(rig.host.wait_idle(T));
    let all = tried.asked.lock().unwrap().clone();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!((all[0].attempt, rec.texts().len()), (2, 1));
    assert_eq!(tried.late(), [Some(Late::CameBack)]);
    assert!(all[0].text.contains("one") && all[0].text.contains("two"));
    client.shutdown();

    let (clock, asks) = (Arc::new(BurstClock::new()), readies());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    let mut known = friends();
    known.push(friend("zed", Trust::Stranger, "chat-dm", "zed-ext"));
    let settle = |c: &mut ouro_sense_host::config::HostConfig| c.settle_ms = 10;
    let rig = rig_in(dir, asks.clone(), settle, known, clock.clone());
    let (client, _rec) = connected(&rig, typing_caps());
    for (key, text) in [("z1", "hi"), ("z2", "it's me")] {
        let message = inbound("chat-dm", "z", "zed-ext", key, text);
        client.send_inbound(&message).unwrap();
    }
    waits_first(&rig, "chat:chat-dm:z1", 0);
    clock.settle();
    assert!(rig.host.wait_idle(T));
    assert_eq!(*asks.readied.lock().unwrap(), Vec::<String>::new());
    assert_eq!(counts(&host_events(&rig, "turn_steered")).len(), 0);
    client.shutdown();
}

#[test]
fn a_turn_that_gets_ready_early_waited_for_nothing() {
    let chat = Chat::new();
    chat.says(&dm("k1", "one"));
    chat.readies_with("one");
    chat.goes_quiet();
    let before = chat.runner.before.lock().unwrap().clone();
    assert_eq!(before, [BeforeReady::default()]);
}

/// Every reason the message itself gives, so a turn that took longer says which it was (#6757).
#[test]
fn a_turn_that_gets_ready_late_says_why() {
    let card = json!({"checkpoint_id": "cp1", "digest": "dig1"});
    let news = json!({"relay": {"from": "another session"}});
    let cases = [
        (json!({"unknown": true}), json!({}), Late::UnknownSender),
        (
            json!({"ask": {"answers": null, "note": "a note"}}),
            json!({}),
            Late::Question,
        ),
        (json!({"bound_approval": card}), json!({}), Late::OpenCard),
        (json!({}), news, Late::News),
    ];
    for (more, meta, late) in cases {
        let (clock, runner) = (Arc::new(BurstClock::new()), readies());
        let rig = burst_rig(clock.clone(), runner.clone());
        let mut params = dm("k1", "one");
        params.transport_meta = meta;
        let mut payload =
            json!({"sense_id": "chat", "key": ONE, "params": params, "bound_approval": null});
        let fields = payload.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        let event = ouro_arc::InboundEvent {
            transport: "chat-dm",
            idempotency_key: ONE,
            payload: &payload,
        };
        rig.store.record_inbound(&event, clock.now_ms()).unwrap();
        let (client, _rec) = connected(&rig, typing_caps());
        wait_for(&format!("a turn that says {late:?}"), || {
            clock.settle();
            runner.late().first() == Some(&Some(late))
        });
        client.shutdown();
    }
}

#[test]
fn a_queued_message_and_a_host_or_sense_that_waits_for_nobody_say_so() {
    let mut queued = dm("k1", "one");
    queued.transport_meta = json!({"mode": QUEUE_MODE});
    for (settle_ms, caps, message, late) in [
        (10, typing_caps(), queued, Late::OnItsOwn),
        (10, text_caps(), dm("k1", "one"), Late::NoTyping),
        (0, typing_caps(), dm("k1", "one"), Late::NoWait),
    ] {
        let runner = readies();
        let rig = rig_on(Arc::new(BurstClock::new()), runner.clone(), |c| {
            c.settle_ms = settle_ms;
        });
        let (client, _rec) = connected(&rig, caps);
        client.send_inbound(&message).unwrap();
        wait_for(&format!("a turn that says {late:?}"), || {
            runner.late() == [Some(late)]
        });
        client.shutdown();
    }
}

/// A clock that does `then` the first time a chat's own thread asks it, which a turn that isn't
/// ready early does as it begins to wait for its sender.
struct AsItWaits {
    clock: BurstClock,
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Clock for AsItWaits {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn instant(&self) -> std::time::Instant {
        if std::thread::current().name() == Some("ouro-chat")
            && let Some(then) = self.then.lock().unwrap().take()
        {
            then();
        }
        self.clock.instant()
    }
}

/// A message held for another copy says for how long, and one whose row can't be read as it is let
/// go says that.
#[test]
fn a_held_message_says_how_long_and_an_unreadable_row_says_so() {
    for unreadable in [false, true] {
        let clock = Arc::new(AsItWaits {
            clock: BurstClock::new(),
            then: Mutex::default(),
        });
        let runner = readies();
        let rig = rig_on(clock.clone(), runner.clone(), |c| {
            c.settle_ms = 10;
            let transports = vec![TransportBinding {
                transport: "imessage".into(),
                trust_ceiling: Trust::Family,
            }];
            (c.senses).push(SenseBinding::new("imessage", "tok-im", transports, true));
        });
        let other = Arc::new(AnswersLater(Mutex::new(Say::Wait), true));
        rig.host.set_copies(other.clone());
        let (client, _rec) = connect(&rig.host, "imessage", "tok-im", typing_caps());
        assert!(client.wait_connected(T));
        let text = inbound("imessage", "c1", "dana-ext", "h1", "is it done?");
        client.send_inbound(&text).unwrap();
        if unreadable {
            let db = rusqlite::Connection::open(rig.store.path()).unwrap();
            db.execute_batch("ALTER TABLE turn_attempts RENAME TO unreadable")
                .unwrap();
            *clock.then.lock().unwrap() = Some(Box::new(move || {
                db.execute_batch("ALTER TABLE unreadable RENAME TO turn_attempts")
                    .unwrap();
            }));
        }
        clock.clock.settle();
        *other.0.lock().unwrap() = Say::Act;
        wait_for("its turn", || !runner.before.lock().unwrap().is_empty());
        let before = runner.before.lock().unwrap()[0];
        assert!(before.held_ms >= 10, "{before:?}");
        let late = unreadable.then_some(Late::StoreFailed);
        assert_eq!(before.late, late, "{before:?}");
        client.shutdown();
    }
}

/// Another copy that answers "theirs", and that takes a while to say so and to let "slow" go.
#[derive(Default)]
struct SlowToSay(Mutex<u32>);

impl Copies for SlowToSay {
    fn alone(&self) -> bool {
        false
    }
    fn done(&self, _: &str) -> bool {
        false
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
    fn take(&self, key: &str, _: &str, _: &str, _: Option<&str>) -> Option<Say> {
        let say = match key.rsplit(':').next() {
            Some("slow") => Say::Act,
            Some("theirs") => Say::Done,
            _ => return Some(Say::Act),
        };
        let mut asked = self.0.lock().unwrap();
        *asked += 1;
        asked.is_multiple_of(6).then_some(say)
    }
}

/// Chats that waited for a place each say how long their own message was held, and not how long the
/// one before it in line was.
#[test]
fn a_hold_is_counted_for_the_chat_that_was_held() {
    let (go, gate) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let runner = Arc::new(Readies {
        prepare: Box::new(move |req| {
            if req.text.contains("busy") {
                gate.lock().unwrap().recv_timeout(T).unwrap();
            }
            None
        }),
        readied: Mutex::default(),
        asked: Mutex::default(),
        before: Mutex::default(),
    });
    let rig = rig_on(Arc::new(BurstClock::new()), runner.clone(), |c| {
        c.max_queued_turns = 1;
        c.settle_ms = 0;
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        (c.senses).push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    rig.host.set_copies(Arc::new(SlowToSay::default()));
    let (client, _rec) = connect(&rig.host, "imessage", "tok-im", typing_caps());
    assert!(client.wait_connected(T));
    for (at, key) in ["busy", "slow", "theirs", "quick"].into_iter().enumerate() {
        let text = inbound("imessage", key, "dana-ext", key, key);
        client.send_inbound(&text).unwrap();
        wait_for("it to be in line", || {
            let intake = rig.host.intake_snapshot();
            (&intake["running"], &intake["waiting"]) == (&json!(1), &json!(at))
        });
    }
    go.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    let held: Vec<_> = (runner.before.lock().unwrap().iter())
        .map(|before| before.held_ms)
        .collect();
    assert_eq!(held.len(), 3, "{held:?}");
    assert!(held[1] >= 500 && held[2] < 500, "{held:?}");
    client.shutdown();
}
