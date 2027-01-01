//! What another of the agent's sessions has for a chat is an ordinary message to that chat: it
//! joins the turn running there or gets one of its own, and that turn decides what to say.

use crate::common::*;
use ouro_core::exec::Trust;
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{InboundParams, SenseClient};
use serde_json::json;
use std::sync::{Arc, Mutex};

const FROM: &str = "scheduled:job-1";
const HEAD: &str = "[brought here by your session ";

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

fn put(rig: &Rig, asked: &InboundParams, trust: Trust, key: &str, text: &str) {
    (rig.host.put_in_chat("chat", asked, FROM, trust, key, text)).unwrap();
}

/// What a turn was asked, who it answered at what trust, and what it read as it ran.
#[derive(Clone, Debug)]
struct Ran {
    asked: String,
    who: String,
    trust: Trust,
    thread: Option<String>,
    read: Vec<String>,
}

impl Ran {
    fn all(&self) -> String {
        format!("{}\n{}", self.asked, self.read.join("\n"))
    }
}

type Log = Arc<Mutex<Vec<Ran>>>;

/// A turn whose text holds "wait" stands at the gate, reads what has come by then, and ends with
/// `reply`.
fn runner(gate: &Arc<Gate>, reply: fn(&Ran) -> TurnReply) -> (Arc<FnRunner>, Log) {
    let (log, gate) = (Log::default(), gate.clone());
    let kept = log.clone();
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        let mut ran = Ran {
            asked: req.text.clone(),
            who: req.sender.external_id.clone(),
            trust: req.sender.effective,
            thread: req.reply_to.as_ref().and_then(|to| to.in_reply_to.clone()),
            read: Vec::new(),
        };
        if req.text.contains("wait") {
            gate.pass();
            ran.read = req.cancel.take_steering();
        }
        let reply = reply(&ran);
        kept.lock().unwrap().push(ran);
        reply
    });
    (run, log)
}

fn ok(_: &Ran) -> TurnReply {
    TurnReply::Text("ok".into())
}

fn open(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    (client, rec)
}

fn ran(log: &Log) -> Vec<Ran> {
    log.lock().unwrap().clone()
}

fn idle(rig: &Rig) {
    assert!(rig.host.wait_idle(T));
    assert_eq!(rig.host.idle_counts(), (0, 0));
}

#[test]
fn a_quiet_chat_gets_one_turn_which_says_it() {
    let (run, log) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    for _ in 0..2 {
        put(
            &rig,
            &dm("k1", "hi"),
            Trust::Family,
            "job:1:1",
            "The cake is ordered.",
        );
        idle(&rig);
    }
    let ran = ran(&log);
    assert_eq!(ran.len(), 1, "a repeated key brings nothing new: {ran:?}");
    assert!(ran[0].asked.starts_with(HEAD), "{}", ran[0].asked);
    assert!(ran[0].asked.ends_with("\nThe cake is ordered."));
    assert_eq!(rec.texts(), ["ok"]);
    client.shutdown();
}

#[test]
fn a_busy_chat_reads_it_at_its_next_step() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "wait")).unwrap();
    gate.wait_reached(1);
    put(
        &rig,
        &dm("k1", "wait"),
        Trust::Family,
        "job:1:1",
        "It's done.",
    );
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(ran[0].all().contains("It's done."), "{ran:?}");
    assert_eq!(rec.texts(), ["ok"]);
    client.shutdown();
}

#[test]
fn news_from_a_session_trusted_less_gets_a_turn_of_that_trust() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    client.send_inbound(&dm("k1", "wait")).unwrap();
    gate.wait_reached(1);
    put(&rig, &dm("k1", ""), Trust::Friend, "job:1:1", "low");
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(!ran[0].all().contains("low"));
    assert_eq!((ran[0].trust, ran[1].trust), (Trust::Family, Trust::Friend));
    client.shutdown();
}

#[test]
fn a_persons_text_goes_ahead_of_news_that_waits() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let group = |who: &str, key: &str, text: &str| {
        let mut p = inbound("chat-dm", "room", who, key, text);
        p.transport_meta = json!({"is_group": true, "admitted": true});
        p
    };
    client
        .send_inbound(&group("alice-ext", "k1", "wait"))
        .unwrap();
    gate.wait_reached(1);
    // Bob asked for the first; neither can join Alice's turn.
    put(
        &rig,
        &group("bob-ext", "k0", ""),
        Trust::Family,
        "job:1:1",
        "Bob's news",
    );
    client
        .send_inbound(&group("erin-ext", "k2", "Erin's text"))
        .unwrap();
    wait_for("Erin's text to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k2").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    let who: Vec<_> = ran(&log).into_iter().map(|r| r.who).collect();
    assert_eq!(who, ["alice-ext", "erin-ext", "bob-ext"]);
    client.shutdown();
}

#[test]
fn a_persons_text_opens_the_turn_when_news_waits_for_a_free_place() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |c| c.max_queued_turns = 1);
    let (client, _) = open(&rig);
    client
        .send_inbound(&inbound("chat-dm", "other", "bob-ext", "b1", "wait"))
        .unwrap();
    gate.wait_reached(1);
    put(&rig, &dm("k0", ""), Trust::Friend, "job:1:1", "news");
    client.send_inbound(&dm("k1", "my question")).unwrap();
    wait_for("the question to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k1").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran[1].asked, "my question", "{ran:?}");
    assert_eq!(ran[1].trust, Trust::Family);
    assert!(ran[2].asked.contains("news"));
    client.shutdown();
}

#[test]
fn a_persons_text_joins_the_turn_that_news_started() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    put(&rig, &dm("k0", ""), Trust::Friend, "job:1:1", "wait: news");
    gate.wait_reached(1);
    client.send_inbound(&dm("k1", "and my question")).unwrap();
    wait_for("the question to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k1").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(ran[0].read.join("\n").contains("and my question"));
    client.shutdown();
}

#[test]
fn it_answers_in_the_thread_it_was_asked_in() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let mut threaded = dm("k0", "");
    threaded.transport_meta = json!({"message_id": "m2", "reply_to": {"message_id": "m1"}});
    put(&rig, &threaded, Trust::Family, "job:1:1", "for the thread");
    idle(&rig);
    // News for the main chat that a turn in a thread reads says where it goes.
    threaded.idempotency_key = "k1".into();
    threaded.content_blocks = dm("", "wait").content_blocks;
    client.send_inbound(&threaded).unwrap();
    gate.wait_reached(1);
    put(
        &rig,
        &dm("k2", ""),
        Trust::Family,
        "job:2:1",
        "for the chat",
    );
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran[0].thread.as_deref(), Some("m1"));
    let read = ran[1].read.join("\n");
    assert!(
        read.contains("reply_to is not the one this turn opened with"),
        "{read}"
    );
    assert!(!read.contains(r#""in_reply_to""#), "{read}");
    client.shutdown();
}

#[test]
fn a_disconnect_or_a_restart_gives_it_once() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    assert!(rig.host.wait_idle(T));
    let (run, log) = runner(&Arc::default(), ok);
    let rig = reopen(rig, run);
    let (client, _) = open(&rig);
    wait_for("the news to be read", || !log.lock().unwrap().is_empty());
    idle(&rig);
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(ran[0].asked.contains("news"));
    client.shutdown();
}

/// Which of them the model refused isn't known, so each gets one turn that reads nothing else.
#[test]
fn what_was_refused_together_with_news_is_read_again_alone_and_once() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, |ran| match ran.all().contains("a dreadful thing") {
        true => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
        false => ok(ran),
    });
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "wait: my question")).unwrap();
    gate.wait_reached(1);
    let news = "a dreadful thing happened";
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", news);
    client.send_inbound(&dm("k2", "and one more")).unwrap();
    wait_for("the second text to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k2").unwrap().is_some()
    });
    gate.release();
    gate.wait_reached(2);
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 4, "{ran:?}");
    assert_eq!(ran[0].read.len(), 2, "{ran:?}");
    assert_eq!(ran[1].asked, "wait: my question");
    assert!(ran[1].read.is_empty(), "it is read alone: {ran:?}");
    assert_eq!(ran[2].asked, "and one more");
    assert!(ran[3].asked.ends_with(news) && ran[3].read.is_empty());
    let said = rec.texts();
    assert_eq!(said[..2], ["ok", "ok"], "{said:?}");
    assert_eq!(said.len(), 3, "the refusal is said once: {said:?}");
    client.shutdown();
}

/// The host stopped after it wrote down what to read again and before it wrote down the refusal.
#[test]
fn a_message_to_be_read_again_alone_is_read_once_after_a_crash() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    rig.host.notices().set_paused(true, 1).unwrap();
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    let sql = "SELECT payload FROM inbound_journal WHERE transport = ?1";
    let mut row = rig.store.find_payload(sql, &["chat-dm"]).unwrap().unwrap();
    let key = |row: &serde_json::Value| row["key"].as_str().unwrap().to_string();
    let first = key(&row);
    row["key"] = json!(format!("{first}#alone"));
    let id = row["params"]["idempotency_key"].as_str().unwrap();
    row["params"]["idempotency_key"] = json!(format!("{id}#alone"));
    let event = ouro_arc::InboundEvent {
        transport: "chat-dm",
        idempotency_key: &key(&row),
        payload: &row,
    };
    rig.store.record_inbound(&event, 1).unwrap();
    rig.host.notices().set_paused(false, 2).unwrap();
    let (run, log) = runner(&Arc::default(), ok);
    let rig = reopen(rig, run);
    let (client, _) = open(&rig);
    wait_for("the news to be read", || !ran(&log).is_empty());
    idle(&rig);
    assert_eq!(ran(&log).len(), 1, "{:?}", ran(&log));
    assert!(rig.store.turn_refused(&first).unwrap());
    client.shutdown();
}

/// Its turn failed for good, so the chat's next turn is told of it, as of a person's text.
#[test]
fn news_whose_turn_failed_is_owed_and_said_to_be_the_agents_own() {
    let (run, log) = runner(&Arc::default(), |ran| {
        match ran.asked.contains("[harness: owed]") {
            false if ran.asked.contains("news") => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "cut off".into(),
            },
            _ => ok(ran),
        }
    });
    let rig = rig_with(run, |c| c.max_turn_attempts = 1);
    let (client, _) = open(&rig);
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    idle(&rig);
    client.send_inbound(&dm("k1", "hello")).unwrap();
    idle(&rig);
    let last = ran(&log).pop().unwrap().asked;
    assert!(last.contains(", another of your sessions:\n"), "{last}");
    assert!(last.contains("  > news"), "{last}");
    client.shutdown();
}

#[test]
fn news_for_somebody_no_longer_known_ends_there() {
    let (run, log) = runner(&Arc::default(), ok);
    let rig = rig_with_friends(run, |_| {}, Vec::new());
    let (client, rec) = open(&rig);
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    idle(&rig);
    assert!(ran(&log).is_empty());
    assert!(rec.texts().is_empty());
    client.shutdown();
}

#[test]
fn who_asked_is_found_for_a_chat_a_side_turn_and_a_chat_that_is_named() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, _rec) = open(&rig);
    client.send_inbound(&dm("k1", "hi")).unwrap();
    idle(&rig);
    let who = |session: &str, named| {
        let (sense, asked) = rig.host.asked_by(session, named, Trust::Family)?;
        assert!(asked.content_blocks.is_empty(), "their words stay behind");
        Some((sense, asked.conversation_id, asked.sender_external_id))
    };
    let alice = Some((
        "chat".to_string(),
        "c1".to_string(),
        "alice-ext".to_string(),
    ));
    let named = Some(("chat", "c1"));
    assert_eq!(who("chat-dm:c1", None), alice);
    assert_eq!(who("chat-dm:c1#side", None), alice);
    assert_eq!(who("cli", named), alice);
    assert_eq!(who("cli", None), None);
    assert_eq!(who("cli", Some(("chat", "nobody"))), None);
    client.shutdown();
}

#[test]
fn a_named_topic_finds_its_own_sender_after_another_topic_was_active() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    client.send_inbound(&dm("main", "hello")).unwrap();
    idle(&rig);
    for (id, sender, topic) in [("k1", "alice-ext", "one#more"), ("k2", "bob-ext", "two")] {
        let mut p = inbound("chat-dm", "c1", sender, id, "hi");
        p.thread_id = Some(topic.into());
        client.send_inbound(&p).unwrap();
        idle(&rig);
    }
    for (session, named) in [
        ("chat-dm:c1#one#more", None),
        ("cli", Some(("chat", "chat:c1#one#more"))),
        ("cli", Some(("chat", "chat-dm:c1#one#more"))),
    ] {
        let (_, p) = rig.host.asked_by(session, named, Trust::Family).unwrap();
        assert_eq!(p.sender_external_id, "alice-ext");
        assert_eq!(p.thread_id.as_deref(), Some("one#more"));
    }
    assert!(
        rig.host
            .asked_by("cli", Some(("chat", "chat:c1#two")), Trust::Family)
            .is_none()
    );
    client.shutdown();
}

#[test]
fn a_main_chat_keeps_its_sender_and_trust_after_a_topic_becomes_active() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    client.send_inbound(&dm("main", "hello")).unwrap();
    idle(&rig);
    let mut topic = inbound("chat-dm", "c1", "bob-ext", "later", "hi");
    topic.thread_id = Some("two".into());
    client.send_inbound(&topic).unwrap();
    idle(&rig);
    for address in ["c1", "chat:c1", "chat-dm:c1"] {
        for trust in [Trust::Friend, Trust::Family] {
            let (_, p) = rig
                .host
                .asked_by("cli", Some(("chat", address)), trust)
                .unwrap();
            assert_eq!(p.sender_external_id, "alice-ext", "{address}");
            assert_eq!(p.thread_id, None);
        }
    }
    let (_, p) = rig
        .host
        .asked_by("chat-dm:c1", None, Trust::Family)
        .unwrap();
    assert_eq!(p.sender_external_id, "alice-ext");
    assert_eq!(p.thread_id, None);
    client.shutdown();
}

#[test]
fn only_someone_known_and_trusted_as_much_is_who_asked() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, _rec) = open(&rig);
    let asked = |at| rig.host.asked_by("cli", Some(("chat", "c1")), at);
    client.send_inbound(&dm("k1", "hi")).unwrap();
    client
        .send_inbound(&inbound("chat-dm", "c1", "bob-ext", "k2", "me too"))
        .unwrap();
    idle(&rig);
    assert!(asked(Trust::Family).is_none(), "Bob isn't family");
    assert!(asked(Trust::Friend).is_some());
    client
        .send_inbound(&inbound("chat-dm", "c1", "who-ext", "k3", "and me"))
        .unwrap();
    idle(&rig);
    assert!(asked(Trust::Friend).is_none());
    assert!(rig.host.person_in("chat", "c1").is_none());
    client.shutdown();
}

#[test]
fn a_pause_holds_it_over_a_restart() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    rig.host.notices().set_paused(true, 1).unwrap();
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    let (run, log) = runner(&Arc::default(), ok);
    let rig = reopen(rig, run);
    let (client, _) = open(&rig);
    client.send_inbound(&dm("k1", "hi")).unwrap();
    wait_for("the text to be read", || !log.lock().unwrap().is_empty());
    assert!(rig.host.wait_idle(T));
    let read: Vec<_> = ran(&log).into_iter().map(|r| r.asked).collect();
    assert!(!read[0].starts_with(HEAD), "{read:?}");
    assert_eq!(read.len(), 1, "{read:?}");
    rig.host.notices().set_paused(false, 2).unwrap();
    rig.host.notify_pause(false);
    wait_for("the news to be read", || ran(&log).len() == 2);
    client.shutdown();
}

#[test]
fn a_pause_holds_what_already_waits_behind_a_turn() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let group = |who: &str, key: &str, text: &str| {
        let mut p = inbound("chat-dm", "room", who, key, text);
        p.transport_meta = json!({"is_group": true, "admitted": true});
        p
    };
    client
        .send_inbound(&group("alice-ext", "k1", "wait"))
        .unwrap();
    gate.wait_reached(1);
    // Bob asked for it, so it can't join Alice's turn.
    let bob = group("bob-ext", "k0", "");
    put(&rig, &bob, Trust::Family, "job:1:1", "news");
    rig.host.notices().set_paused(true, 1).unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(ran(&log).len(), 1, "held");
    rig.host.notices().set_paused(false, 2).unwrap();
    rig.host.notify_pause(false);
    wait_for("the news to be read", || ran(&log).len() == 2);
    client.shutdown();
}

#[test]
fn a_group_is_still_one_and_nobody_counts_as_having_written() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let mut asked = dm("k1", "hi");
    asked.transport_meta = json!({"chat_type": "supergroup"});
    put(&rig, &asked, Trust::Family, "job:1:1", "news");
    let sql = "SELECT payload FROM inbound_journal WHERE transport = ?1";
    let row = rig.store.find_payload(sql, &["chat-dm"]).unwrap().unwrap();
    assert_eq!(row["params"]["transport_meta"]["chat_type"], "supergroup");
    assert_eq!(rig.store.last_activity_ms(0).unwrap(), None);
}
