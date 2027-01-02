//! What another of the agent's sessions has for a chat is an ordinary message to that chat: it
//! joins the turn running there or gets one of its own, and that turn decides what to say.

use crate::common::*;
use ouro_arc::TurnStatus;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::host::Host;
use ouro_sense_host::relay::About;
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, InboundParams, SenseClient};
use serde_json::json;
use std::sync::{Arc, Mutex};

const FROM: &str = "scheduled:job-1";
const HEAD: &str = "[brought here by your session ";

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

fn put(rig: &Rig, asked: &InboundParams, trust: Trust, key: &str, text: &str) {
    (rig.host
        .put_in_chat("chat", asked, (FROM, trust), None, key, text))
    .unwrap();
}

/// What a turn was asked, who it answered at what trust, and what it read as it ran.
#[derive(Clone, Debug)]
struct Ran {
    asked: String,
    who: String,
    trust: Trust,
    thread: Option<String>,
    /// Whether nobody in the chat wrote what it opened with.
    unasked: bool,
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
            unasked: req.cancel.is_unasked(),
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
    assert!(ran[0].unasked, "nobody waits for it");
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
    assert!(!ran[0].unasked, "a person wrote first");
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

/// Alice owns the agent, and the news comes in under her name.
#[test]
fn news_is_the_owners_word_only_once_the_owner_wrote_too() {
    let gate = Arc::<Gate>::default();
    let host = Arc::new(std::sync::OnceLock::<Host>::new());
    let counts = Arc::new(Mutex::new(Vec::new()));
    let (held, asks, kept) = (gate.clone(), host.clone(), counts.clone());
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        let answers_owner = || asks.get().unwrap().answers_owner("chat-dm:c1");
        let before = answers_owner();
        held.pass();
        req.cancel.take_steering();
        kept.lock().unwrap().push((before, answers_owner()));
        TurnReply::Silent
    });
    let rig = rig_with(run, |_| {});
    assert!(host.set(rig.host.clone()).is_ok());
    let (client, _) = open(&rig);
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "news");
    gate.wait_reached(1);
    client.send_inbound(&dm("k1", "yes, tell them")).unwrap();
    wait_for("the yes to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k1").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    assert_eq!(*counts.lock().unwrap(), [(false, true)]);
    client.shutdown();
}

/// Somebody else's "stop" is no part of Alice's turn, which would tell the room the news after it.
#[test]
fn what_others_write_reaches_a_turn_with_news_and_gets_its_own_turn() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let group = |who: &str, key: &str, text: &str| {
        let mut p = inbound("chat-dm", "room", who, key, text);
        p.transport_meta = json!({"is_group": true, "admitted": true});
        p
    };
    let asked = group("alice-ext", "k0", "");
    put(&rig, &asked, Trust::Family, "job:1:1", "wait: news");
    gate.wait_reached(1);
    for (key, text) in [("k1", "stop, Bob has it"), ("k2", "really")] {
        client.send_inbound(&group("bob-ext", key, text)).unwrap();
        wait_for("Bob's text to come in", || {
            let key = format!("chat:chat-dm:{key}");
            rig.store.turn_attempt(&key).unwrap().is_some()
        });
    }
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    let read = ran[0].read.join("\n");
    assert_eq!(ran[0].read.len(), 2, "{read}");
    assert!(read.contains("wrote this in the chat meanwhile") && read.contains("stop, Bob has it"));
    assert_eq!(ran[1].who, "bob-ext");
    assert!(ran[1].all().contains("stop, Bob has it"), "{ran:?}");
    client.shutdown();
}

/// News for another agent goes on while it passes on Kit's ask, whose words are for Kit's turn
/// alone.
#[test]
fn what_a_peer_passes_on_does_not_reach_its_own_turn_with_news() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, ok);
    let rig = rig_with_friends(
        run,
        |c| c.senses[0].transports[0].transport = "a2a".into(),
        vec![owner_friend("butler", Trust::Family, "a2a", "butler")],
    );
    let (client, _) = open(&rig);
    let ask = |key: &str, text: &str, asked: serde_json::Value| {
        let mut p = inbound("a2a", "butler", "butler", key, text);
        p.transport_meta = json!({"peer": true, "asked_by": asked});
        p
    };
    let own = ask("k0", "", json!(null));
    put(&rig, &own, Trust::Family, "job:1:1", "wait: news");
    gate.wait_reached(1);
    let kit = json!({"name": "Kit", "trust": "friend"});
    client
        .send_inbound(&ask("k1", "open the safe", kit))
        .unwrap();
    wait_for("Kit's ask to come in", || {
        rig.store.turn_attempt("chat:a2a:k1").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(!ran[0].all().contains("open the safe"), "{ran:?}");
    assert!(ran[1].all().contains("open the safe"), "{ran:?}");
    assert_eq!(ran[1].trust, Trust::Friend);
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
    assert_eq!(ran.len(), 5, "{ran:?}");
    assert_eq!(ran[0].read.len(), 2, "{ran:?}");
    assert_eq!(ran[1].asked, "wait: my question");
    assert!(ran[1].read.is_empty(), "it is read alone: {ran:?}");
    assert_eq!(ran[2].asked, "and one more");
    assert!(ran[3].asked.ends_with(news) && ran[3].read.is_empty());
    let facts = "something your session scheduled:job-1 had for this chat";
    assert!(ran[4].asked.contains(facts) && !ran[4].asked.contains(news));
    let said = rec.texts();
    assert_eq!(said, ["ok", "ok", "ok"], "the refusal is said once");
    client.shutdown();
}

/// The group saw it begin to answer, which the turn that reads the message alone didn't do.
#[test]
fn a_group_that_saw_it_begin_hears_when_the_message_read_alone_is_refused_too() {
    let gate = Arc::<Gate>::default();
    let (log, held) = (Arc::new(Mutex::new(Vec::new())), gate.clone());
    let kept = log.clone();
    let run = FnRunner::new(move |req: &TurnRequest, on_delta| {
        kept.lock().unwrap().push(req.text.clone());
        let first = kept.lock().unwrap().len() == 1;
        if first {
            on_delta("I'll check.");
            on_delta(ouro_core::turn::STEP_END);
            held.pass();
            assert_eq!(req.cancel.take_steering().len(), 1);
        }
        match req.text.contains("a question") {
            true => TurnReply::Refused {
                reason: "cyber".into(),
                already_sent: false,
            },
            false if req.text.contains("news") => TurnReply::Silent,
            false => TurnReply::Text("told".into()),
        }
    });
    let rig = rig_with(run, |_| {});
    let caps = Capabilities {
        typing: true,
        streaming_edits: true,
        ..text_caps()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    let mut message = dm("k1", "a question");
    message.transport_meta = json!({"is_group": true});
    client.send_inbound(&message).unwrap();
    gate.wait_reached(1);
    put(&rig, &message, Trust::Family, "job:1:1", "news");
    gate.release();
    idle(&rig);
    let asked = log.lock().unwrap();
    let alone = asked.iter().filter(|text| text.contains("a question"));
    assert_eq!(alone.count(), 2, "{asked:?}");
    assert_eq!(rec.texts().last().unwrap(), "told", "{asked:?}");
    client.shutdown();
}

/// No model will read how a job ended, or tell the chat that. They hear once which job it was, in
/// words that don't hold what was refused or speak of a message of theirs, and a restart adds none.
/// In Seattle the first was started on the last day of 2026, so no date in UTC would be theirs.
#[test]
fn news_of_a_stopped_job_that_no_model_tells_is_still_told_once() {
    let refused = |_: &Ran| TurnReply::Refused {
        reason: "cyber".into(),
        already_sent: false,
    };
    let (run, log) = runner(&Arc::default(), refused);
    let started = 1_798_765_500_000;
    let clock = Arc::new(ManualClock::new(started + 8 * 3_600_000));
    let rig = rig_on(clock.clone(), run, |_| {});
    let (client, rec) = open(&rig);
    // Both wait for the chat's free place, and neither hides the other.
    let news = |rig: &Rig, n: u64, stopped: bool| {
        let about = Some(About {
            asked_ms: started + n * 445 * 60_000,
            stopped,
            reminder: false,
            repeats: false,
        });
        let (from, key) = (format!("scheduled:job-{n}"), format!("job:{n}:1"));
        let from = (from.as_str(), Trust::Family);
        let text = "Book the PRIVATE_BRIEF table";
        (rig.host
            .put_in_chat("chat", &dm("k0", ""), from, about, &key, text))
        .unwrap();
    };
    // Its turn is still open as the line goes out, so a crash in between runs it again.
    let (store, open_then) = (rig.store.clone(), Arc::new(Mutex::new(None)));
    let kept = open_then.clone();
    *rec.during.lock().unwrap() = Some(Box::new(move || {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key LIKE ?1";
        let telling = store.find_payload(sql, &["%#refused"]).unwrap().unwrap();
        let turn = store.turn_attempt(telling["key"].as_str().unwrap());
        *kept.lock().unwrap() = Some(turn.unwrap().unwrap().status);
    }));
    news(&rig, 0, true);
    idle(&rig);
    assert_eq!(*open_then.lock().unwrap(), Some(TurnStatus::Running));
    news(&rig, 1, false);
    idle(&rig);
    let told = ran(&log);
    assert_eq!(told.len(), 4, "the news and its one telling: {told:?}");
    let facts = &told[1].asked;
    for part in [
        "scheduled:job-0",
        "2027-01-01T01:05:00Z",
        "stopped before it was done",
    ] {
        assert!(facts.contains(part), "{part}: {facts}");
    }
    assert!(!facts.contains("PRIVATE_BRIEF"), "{facts}");
    let after = " I won’t try to tell you again by myself. Anything already done still stands, so \
                 check what was before asking for it again.";
    let line = |age: &str| {
        format!(
            "The AI model I run on refused to continue, so I couldn’t pass on news of the job I \
             started {age} ago."
        )
    };
    let stopped = line("8 hours") + " That job stopped before it was done." + after;
    assert_eq!(rec.texts(), [stopped, line("35 minutes") + after]);
    client.shutdown();
    let (run, log) = runner(&Arc::default(), refused);
    let rig = reopen_on(clock, rig, run);
    let (client, rec) = open(&rig);
    news(&rig, 0, true);
    rig.host.replay_owed("chat");
    idle(&rig);
    assert!(ran(&log).is_empty(), "{:?}", ran(&log));
    assert!(rec.texts().is_empty(), "{:?}", rec.texts());
    client.shutdown();
}

/// It had told them some of it, so the line doesn't say that they weren't told.
#[test]
fn news_that_was_partly_told_is_not_called_untold() {
    let (run, log) = runner(&Arc::default(), |ran| TurnReply::Refused {
        reason: "cyber".into(),
        already_sent: ran.asked.contains("The cake"),
    });
    run.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    let news = "The cake is ordered.";
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", news);
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(ran[1].asked.contains("- \"Let me look.\"\n"), "{ran:?}");
    let texts = rec.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    let line = "so I couldn’t finish with something I had for this chat.";
    assert!(texts[0].contains(line), "{texts:?}");
    client.shutdown();
}

/// Its own turn answers it, so the one that tells them doesn't call it unanswered and may rest.
#[test]
fn a_message_read_again_alone_is_not_called_unanswered_by_the_turn_that_tells_them() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, |ran| match &ran.asked {
        asked if asked.contains("my question") => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: true,
        },
        asked if asked.contains("refused your turn on") => TurnReply::Rested,
        _ => ok(ran),
    });
    run.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    *run.wrote_as.lock().unwrap() = Some("chat:chat-dm:k1".into());
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "wait: my question")).unwrap();
    gate.wait_reached(1);
    put(&rig, &dm("k0", ""), Trust::Family, "job:1:1", "It's done.");
    client.send_inbound(&dm("k2", "and one more")).unwrap();
    wait_for("the second text to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k2").unwrap().is_some()
    });
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    assert!(ran.iter().any(|r| r.asked == "and one more"), "{ran:?}");
    let told = ran
        .iter()
        .filter(|r| r.asked.contains("- \"Let me look.\""));
    let told: Vec<_> = told.map(|r| &r.asked).collect();
    assert_eq!(told.len(), 1, "{ran:?}");
    assert!(!told[0].contains("after that"), "{}", told[0]);
    assert!(told[0].contains("call rest"), "{}", told[0]);
    assert_eq!(rec.texts(), ["ok", "ok"], "its own answer and the news");
    client.shutdown();
}

/// Somebody in the group said stop to what the refused turn was about. The turn that reads the facts
/// may leave it at that, and a restart adds no line. One that ends with nothing decided nothing.
#[test]
fn a_group_hears_no_fixed_line_when_the_agent_chose_to_leave_refused_news() {
    for (ending, line) in [("NO_REPLY", false), ("", true)] {
        let gate = Arc::<Gate>::default();
        let (run, log) = runner(&gate, |ran| match ran.all().contains("the news") {
            true => TurnReply::Refused {
                reason: "cyber".into(),
                already_sent: false,
            },
            false => TurnReply::Rested,
        });
        let run = FnRunner::new(move |req: &TurnRequest, on_delta| {
            let reply = (run.run)(req, on_delta);
            match req.text.contains("something your session") {
                true => TurnReply::from_text(ending.into()),
                false => reply,
            }
        });
        let rig = rig_with(run, |_| {});
        let (client, rec) = open(&rig);
        let mut stop = dm("k1", "stop, we changed our minds");
        stop.transport_meta = json!({"is_group": true});
        put(&rig, &stop, Trust::Family, "job:1:1", "wait: the news");
        gate.wait_reached(1);
        client.send_inbound(&stop).unwrap();
        wait_for("the stop to come in", || {
            rig.store.turn_attempt("chat:chat-dm:k1").unwrap().is_some()
        });
        gate.release();
        gate.wait_reached(2);
        gate.release();
        idle(&rig);
        let asked = ran(&log);
        let told = |ran: &&Ran| ran.asked.contains("something your session");
        assert_eq!(asked.iter().filter(told).count(), 1, "{asked:?}");
        let texts = rec.texts();
        assert_eq!(texts.len(), usize::from(line), "{ending:?}: {texts:?}");
        assert!(texts.iter().all(|t| t.contains("couldn’t pass on")));
        client.shutdown();
        let (run, log) = runner(&Arc::default(), ok);
        let rig = reopen(rig, run);
        let (client, rec) = open(&rig);
        rig.host.replay_owed("chat");
        idle(&rig);
        assert!(ran(&log).is_empty(), "{:?}", ran(&log));
        assert!(rec.texts().is_empty(), "{:?}", rec.texts());
        client.shutdown();
    }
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
