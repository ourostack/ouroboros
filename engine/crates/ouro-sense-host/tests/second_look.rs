//! After it answered one person, the agent reads once more what they wrote (ouroboros#4111). The
//! answer doesn't wait for it, and nobody hears of a look that comes to nothing.

use crate::common::*;
use ouro_core::exec::Trust;
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, ContentBlock, InboundParams, SenseClient, TypingState, method};
use serde_json::json;
use std::sync::{Arc, Mutex};

const LOOK: &str = "look again after ";

type Log = Arc<Mutex<Vec<String>>>;

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

/// A turn that reads "wait" stands at the gate, and then reads what has come by then.
fn runner(gate: &Arc<Gate>, look: fn() -> TurnReply) -> (Arc<FnRunner>, Log) {
    let (log, gate) = (Log::default(), gate.clone());
    let kept = log.clone();
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        let mut asked = req.text.clone();
        kept.lock().unwrap().push(asked.clone());
        if asked.contains("wait") {
            gate.pass();
            let more = req.cancel.take_steering().join("\n");
            kept.lock().unwrap().push(more.clone());
            asked += &more;
        }
        match asked.contains(LOOK) {
            true => look(),
            false => TurnReply::Text(format!("re: {asked}")),
        }
    });
    *run.look.lock().unwrap() = Some(|after| Some(format!("{LOOK}{after}")));
    (run, log)
}

fn open(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    (client, rec)
}

fn came(rig: &Rig, key: &str) {
    wait_for("it to come in", || {
        let key = format!("chat:chat-dm:{key}");
        rig.store.turn_attempt(&key).unwrap().is_some()
    });
}

fn idle(rig: &Rig) {
    assert!(rig.host.wait_idle(T));
    assert_eq!(rig.host.idle_counts(), (0, 0));
}

fn requests(rig: &Rig, key: &str) -> Vec<String> {
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    let mut row = rig.store.find_payload(sql, &[key]).unwrap().unwrap();
    let params = serde_json::from_value(row["params"].take()).unwrap();
    ouro_sense_host::host::reviewed_turns(&params)
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_look_follows_the_answer_and_only_what_it_finds_is_sent() {
    for (look, sent) in [
        ((|| TurnReply::Text("and milk, yes".into())) as fn() -> _, 2),
        (|| TurnReply::Rested, 1),
        (|| TurnReply::Silent, 1),
        (
            || TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "the model is out".into(),
            },
            1,
        ),
    ] {
        let (run, log) = runner(&Arc::default(), look);
        let rig = rig_with(run, |_| {});
        let (client, rec) = open(&rig);
        client.send_inbound(&dm("k1", "bread? milk?")).unwrap();
        idle(&rig);
        let looks = format!("{LOOK}chat:chat-dm:k1");
        assert_eq!(*log.lock().unwrap(), ["bread? milk?", &looks]);
        assert_eq!(
            rec.texts(),
            ["re: bread? milk?", "and milk, yes"][..sent],
            "a look gets no look, and what came to nothing isn't told"
        );
        client.shutdown();
    }
}

#[test]
fn a_second_look_answers_the_request_not_the_message_it_quoted() {
    let addresses = Arc::new(Mutex::new(Vec::new()));
    let seen = addresses.clone();
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        let to = req.reply_to.as_ref().and_then(|to| to.in_reply_to.clone());
        seen.lock().unwrap().push(to);
        TurnReply::Text("Checked.".into())
    });
    *run.look.lock().unwrap() = Some(|after| Some(format!("{LOOK}{after}")));
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let mut ask = dm("fare", "How much?");
    ask.transport_meta = json!({"message_id":5,"reply_to":{"message_id":3}});
    client.send_inbound(&ask).unwrap();
    idle(&rig);
    assert_eq!(
        *addresses.lock().unwrap(),
        [Some("5".to_owned()), Some("5".to_owned())]
    );
    client.shutdown();
}

#[test]
fn nobody_sees_typing_while_a_look_finds_nothing() {
    let gate = Arc::<Gate>::default();
    let (run, _) = runner(&gate, || TurnReply::Rested);
    *run.look.lock().unwrap() = Some(|_| Some(format!("{LOOK}wait")));
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "hi")).unwrap();
    gate.wait_reached(1);
    let starts = || {
        // The sense reads in order, so a round trip brings what was sent before it.
        *rec.probe.lock().unwrap() = Some(Ok("here".into()));
        assert!(rig.host.ask("chat", method::PROBE).is_ok());
        let typing = rec.typing.lock().unwrap();
        typing.iter().filter(|t| **t == TypingState::Start).count()
    };
    let before = starts();
    gate.release();
    idle(&rig);
    assert_eq!((before, starts()), (1, 1), "only its answer showed any");
    client.shutdown();
}

#[test]
fn a_group_and_news_get_no_look() {
    let (run, log) = runner(&Arc::default(), || TurnReply::Rested);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let mut group = inbound("chat-dm", "room", "alice-ext", "g1", "all: hi");
    group.transport_meta = json!({"is_group": true, "admitted": true});
    client.send_inbound(&group).unwrap();
    idle(&rig);
    let news = (("scheduled:job-1", Trust::Family), None, "job:1", "done");
    let (from, about, key, text) = news;
    (rig.host
        .put_in_chat("chat", &dm("k0", ""), from, about, key, text))
    .unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    assert!(log.iter().any(|asked| asked.contains("all: hi")));
    assert!(log.iter().any(|asked| asked.contains("done")));
    assert!(log.iter().all(|asked| !asked.starts_with(LOOK)), "{log:?}");
    client.shutdown();
}

#[test]
fn a_heart_alone_starts_nothing() {
    let (run, log) = runner(&Arc::default(), || TurnReply::Rested);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let mut heart = dm("h1", "");
    heart.content_blocks = vec![ContentBlock::Reaction {
        target_external_id: "m1".into(),
        name: "heart".into(),
    }];
    client.send_inbound(&heart).unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    assert!(log.iter().all(|asked| !asked.starts_with(LOOK)), "{log:?}");
    client.shutdown();
}

/// A message that comes while the agent looks is read there, and is looked at again itself.
#[test]
fn what_they_write_during_a_look_is_answered_and_gets_a_look() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, || TurnReply::Text("and eggs".into()));
    *run.look.lock().unwrap() = Some(|after| match after.ends_with("k1") {
        true => Some(format!("{LOOK}wait")),
        false => Some(format!("{LOOK}{after}")),
    });
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "bread?")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("k2", "eggs?")).unwrap();
    came(&rig, "k2");
    gate.release();
    idle(&rig);
    let log = log.lock().unwrap();
    assert!(log[2].contains("eggs?"), "{log:?}");
    assert_eq!(
        log.iter().filter(|l| l.starts_with(LOOK)).count(),
        2,
        "{log:?}"
    );
    assert_eq!(rec.texts()[..2], ["re: bread?", "and eggs"]);
    client.shutdown();
}

#[test]
fn a_pause_holds_no_look() {
    let (run, log) = runner(&Arc::default(), || TurnReply::Rested);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    rig.host.notices().set_paused(true, 1).unwrap();
    client.send_inbound(&dm("k1", "hi")).unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    assert_eq!(
        log.iter().filter(|l| l.starts_with(LOOK)).count(),
        1,
        "{log:?}"
    );
    client.shutdown();
}

/// A look is shown what the chat is still owed, but only one that writes there answers it. A
/// refused one is on record, so that no later turn reads it, and nobody hears of it.
#[test]
fn what_is_owed_stays_owed_after_a_look_that_writes_nothing() {
    for look in [
        (|| TurnReply::Rested) as fn() -> TurnReply,
        || TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "the model broke".into(),
        },
        || TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
    ] {
        let gate = Arc::<Gate>::default();
        let (run, log) = runner(&gate, look);
        let rig = rig_with(run, |_| {});
        let (client, rec) = open(&rig);
        client.send_inbound(&dm("k1", "wait")).unwrap();
        gate.wait_reached(1);
        // A message of the chat whose turn failed meanwhile.
        let key = "chat:chat-dm:k0";
        let payload = json!({"sense_id": "chat", "key": key, "params": dm("k0", "is it on?")});
        let event = ouro_arc::InboundEvent {
            transport: "chat-dm",
            idempotency_key: key,
            payload: &payload,
        };
        let now = ouro_core::exec::Clock::now_ms(&ouro_core::exec::SystemClock);
        rig.store.record_inbound(&event, now).unwrap();
        rig.store.begin_turn(key, 1, now).unwrap();
        rig.store.fail_turn(key, "broke", 1).unwrap();
        gate.release();
        idle(&rig);
        let refused = matches!(look(), TurnReply::Refused { .. });
        let log = log.lock().unwrap();
        let shown = log.iter().filter(|l| l.contains("> is it on?")).count();
        assert_eq!((log.len(), shown), (3, 1), "{log:?}");
        assert_eq!(rec.texts().len(), 1);
        let owed = rig.store.owed_in_chat("chat-dm", "c1", 0).unwrap();
        let owed: Vec<_> = owed.into_iter().map(|m| m.inbound_key).collect();
        assert_eq!(owed, [key]);
        let looked = rig.store.turn_refused("chat:chat-dm:k1#look").unwrap();
        assert_eq!(looked, refused);
        assert!(rig.store.list_scheduled_tasks().unwrap().is_empty());
        client.shutdown();
    }
}

/// It wrote that more would come, so somebody waits for that.
#[test]
fn a_look_that_wrote_before_it_was_refused_is_told_of() {
    let (run, log) = runner(&Arc::default(), || TurnReply::Refused {
        reason: "safety".into(),
        already_sent: true,
    });
    run.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    *run.wrote_as.lock().unwrap() = Some("chat:chat-dm:k1#look".into());
    run.words.lock().unwrap().text = "The milk too, one moment.".into();
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "bread? milk?")).unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    let facts = &log[2];
    assert!(
        facts.contains("- \"The milk too, one moment.\"\n"),
        "{facts}"
    );
    assert!(
        facts.contains("your second look at what they wrote here"),
        "{facts}"
    );
    assert!(!facts.contains("your session"), "{facts}");
    assert_eq!(rec.texts().len(), 2, "{:?}", rec.texts());
    client.shutdown();
}

/// The same in a chat that streams, where those words weren't sent with a tool.
#[test]
fn a_look_that_streamed_words_before_it_was_refused_is_told_of() {
    let log = Log::default();
    let kept = log.clone();
    let run = FnRunner::new(move |req: &TurnRequest, on_delta| {
        kept.lock().unwrap().push(req.text.clone());
        match req.text.as_str() {
            "bread? milk?" => TurnReply::Text("bread, yes".into()),
            look if look.starts_with(LOOK) => {
                on_delta("The milk too, one moment.");
                on_delta(ouro_core::turn::STEP_END);
                TurnReply::Refused {
                    reason: "safety".into(),
                    already_sent: false,
                }
            }
            _ => TurnReply::Text("No milk: that was blocked.".into()),
        }
    });
    *run.look.lock().unwrap() = Some(|after| Some(format!("{LOOK}{after}")));
    let rig = rig_with(run, |_| {});
    let caps = Capabilities {
        typing: true,
        streaming_edits: true,
        ..text_caps()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "bread? milk?")).unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[2].contains("The milk too, one moment."), "{log:?}");
    let texts = rec.texts();
    let told = texts.iter().filter(|t| *t == "No milk: that was blocked.");
    assert_eq!(told.count(), 1, "{texts:?}");
    client.shutdown();
}

/// A message that comes too late for a turn is answered after it, and one look then covers both.
#[test]
fn a_look_put_off_for_a_newer_message_covers_both() {
    let gate = Arc::<Gate>::default();
    let log = Log::default();
    let (kept, at) = (log.clone(), gate.clone());
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        kept.lock().unwrap().push(req.text.clone());
        if req.text == "bread? milk?" {
            at.pass();
        }
        match req.text.starts_with(LOOK) {
            true => TurnReply::Rested,
            false => TurnReply::Text("yes".into()),
        }
    });
    *run.look.lock().unwrap() = Some(|after| Some(format!("{LOOK}{after}")));
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    client.send_inbound(&dm("k1", "bread? milk?")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("k2", "thanks")).unwrap();
    came(&rig, "k2");
    gate.release();
    idle(&rig);
    client.send_inbound(&dm("k3", "bye")).unwrap();
    idle(&rig);
    let log = log.lock().unwrap();
    let looks: Vec<_> = log.iter().filter(|l| l.starts_with(LOOK)).collect();
    let after = |key: &str| format!("{LOOK}chat:chat-dm:{key}");
    assert_eq!(looks, [&after("k1"), &after("k3")], "{log:?}");
    assert_eq!(
        requests(&rig, "chat:chat-dm:k2#look"),
        ["chat:chat-dm:k1", "chat:chat-dm:k2"]
    );
    assert_eq!(requests(&rig, "chat:chat-dm:k3#look"), ["chat:chat-dm:k3"]);
    client.shutdown();
}

#[test]
fn a_request_ahead_of_a_queued_look_keeps_its_words_and_address() {
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    static QUEUING: LazyLock<Gate> = LazyLock::new(Gate::default);
    static FIRST: AtomicBool = AtomicBool::new(true);
    let gate = Arc::<Gate>::default();
    let (run, _) = runner(&gate, || TurnReply::Rested);
    *run.look.lock().unwrap() = Some(|_| {
        if FIRST.swap(false, Ordering::SeqCst) {
            QUEUING.pass();
        }
        Some(format!("{LOOK}wait"))
    });
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    client.send_inbound(&dm("hi", "morning")).unwrap();
    QUEUING.wait_reached(1);
    let mut ask = dm("fare", "Compare fares. Don't buy.");
    ask.transport_meta = json!({"message_id":"fare","reply_to":{"message_id":"trams"}});
    client.send_inbound(&ask).unwrap();
    QUEUING.release();
    gate.wait_reached(1);
    let other = rig.host.other_threads("chat-dm:c1");
    gate.release();
    idle(&rig);
    assert_eq!(
        requests(&rig, "chat:chat-dm:hi#look"),
        ["chat:chat-dm:hi", "chat:chat-dm:fare"]
    );
    assert!(
        other
            .iter()
            .any(|line| line.contains("Don't buy.") && line.contains(r#""in_reply_to":"fare""#)),
        "{other:?}"
    );
    client.shutdown();
}
