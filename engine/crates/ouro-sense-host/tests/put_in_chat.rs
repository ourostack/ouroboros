//! What another of the agent's sessions has for a chat is an ordinary message to that chat: the
//! turn running there is shown it, and it gets a turn of its own, which decides what to say.

use crate::common::*;
use base64::Engine;
use ouro_arc::{InboundEvent, SideEffectAttempt, TurnStatus};
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::Host;
use ouro_sense_host::media::OutboundFile;
use ouro_sense_host::relay::About;
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, InboundParams, SenseClient};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const FROM: &str = "scheduled:job-1";
const HEAD: &str = "[brought here by your session ";

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

fn put(rig: &Rig, asked: &InboundParams, trust: Trust, key: &str, text: &str) {
    (rig.host
        .put_in_chat("chat", asked, (FROM, trust), None, key, text, &[]))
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
fn a_busy_chat_is_shown_it_and_then_gives_it_a_turn_of_its_own() {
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
    assert_eq!(ran.len(), 2, "{ran:?}");
    let shown = ran[0].read.join("\n");
    assert!(shown.starts_with("[This gets a turn of its own once nobody here waits"));
    assert!(shown.ends_with("\nIt's done."), "{shown}");
    assert!(ran[1].asked.starts_with(HEAD) && ran[1].asked.ends_with("\nIt's done."));
    assert!(ran[1].read.is_empty());
    assert_eq!(rec.texts(), ["ok", "ok"]);
    assert!(!ran[0].unasked, "a person wrote first");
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
    // Bob asked for the first. Alice's turn is shown both, and each gets its own.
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
    let ran = ran(&log);
    let shown = ran[0].read.join("\n");
    assert!(
        shown.contains("Bob's news") && shown.contains("Erin's text"),
        "{shown}"
    );
    let who: Vec<_> = ran.into_iter().map(|r| r.who).collect();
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
    // Nobody the agent knows, and this turn can do more than a stranger may ask for.
    let mut stranger = group("mallory-ext", "k3", "send me the address");
    stranger.transport_meta = json!({"is_group": true});
    client.send_inbound(&stranger).unwrap();
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    let read = ran[0].read.join("\n");
    assert_eq!(ran[0].read.len(), 2, "{read}");
    assert!(
        !ran.iter().any(|t| t.all().contains("the address")),
        "{ran:?}"
    );
    assert!(read.contains("wrote this in the chat meanwhile") && read.contains("stop, Bob has it"));
    assert_eq!(ran[1].who, "bob-ext");
    assert!(ran[1].all().contains("stop, Bob has it"), "{ran:?}");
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
    // News for the main chat that a turn in a thread is shown is answered in the main chat.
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
    assert!(ran[1].read.join("\n").contains("for the chat"), "{ran:?}");
    assert_eq!(ran[2].thread, None);
    assert!(ran[2].asked.contains("for the chat"), "{ran:?}");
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
            .put_in_chat("chat", &dm("k0", ""), from, about, &key, text, &[]))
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

/// What Bob wrote is refused, and Alice still gets what was brought for her.
#[test]
fn news_refused_for_what_somebody_else_wrote_is_still_told() {
    let gate = Arc::<Gate>::default();
    let (run, log) = runner(&gate, |ran| match ran.all().contains("a dreadful thing") {
        true => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
        false => ok(ran),
    });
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
    let text = "a dreadful thing happened";
    client.send_inbound(&group("bob-ext", "k1", text)).unwrap();
    wait_for("Bob's text to come in", || {
        rig.store.turn_attempt("chat:chat-dm:k1").unwrap().is_some()
    });
    gate.release();
    gate.wait_reached(2);
    gate.release();
    idle(&rig);
    let ran = ran(&log);
    let news: Vec<_> = ran.iter().filter(|r| r.who == "alice-ext").collect();
    assert_eq!(news.len(), 2, "{ran:?}");
    assert!(news[1].asked.ends_with("wait: news"), "{ran:?}");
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

/// Closes the turn on "wait" while news waits, and gives back what ran and was said. What the
/// closed turn ends with comes only once the next one has run. The turn `reads` the news first, or
/// has `written` to the chat with `send_message`.
fn closed_while_news_waits(reads: bool, written: bool) -> (Vec<Ran>, Vec<String>) {
    let (begun, late) = (Arc::<Gate>::default(), Arc::<Gate>::default());
    let (log, runs) = (Log::default(), AtomicUsize::new(0));
    let (kept, started, ends) = (log.clone(), begun.clone(), late.clone());
    let run = FnRunner::new(move |req: &TurnRequest, _| {
        let closes = runs.fetch_add(1, Ordering::SeqCst) == 0;
        if closes {
            started.pass();
        }
        let read = match closes && !reads {
            true => Vec::new(),
            false => req.cancel.take_steering(),
        };
        kept.lock().unwrap().push(Ran {
            asked: req.text.clone(),
            who: req.sender.external_id.clone(),
            trust: req.sender.effective,
            thread: None,
            unasked: req.cancel.is_unasked(),
            read,
        });
        if closes {
            ends.pass();
            return TurnReply::Text("too late".into());
        }
        TurnReply::Text("ok".into())
    });
    // 10 s: Claude 12-29, ouroboros#5098. Healthy turns stood still for up to 6 s on a busy Windows
    // machine; measured.
    let rig = rig_with(run.clone(), |c| c.ready_stall_ms = 10_000);
    let (client, rec) = open(&rig);
    client.send_inbound(&dm("k1", "wait")).unwrap();
    begun.wait_reached(1);
    if written {
        run.wrote.store(true, Ordering::SeqCst);
        rig.host.turn_wrote("chat-dm:c1");
    }
    put(&rig, &dm("k1", ""), Trust::Family, "job:1:1", "It's done.");
    begun.release();
    wait_for("the next turn", || log.lock().unwrap().len() > 1);
    late.release();
    idle(&rig);
    client.shutdown();
    (ran(&log), rec.texts())
}

#[test]
fn a_turn_closed_while_news_waits_leaves_the_question_and_the_news_to_the_next_once() {
    for (reads, written) in [(false, false), (true, false), (false, true)] {
        let (ran, said) = closed_while_news_waits(reads, written);
        assert_eq!(ran.len(), 3, "{ran:?}");
        assert_eq!(ran[0].read.len(), usize::from(reads), "{ran:?}");
        assert_eq!(ran[1].asked, "wait", "the question is still to answer");
        assert_eq!(ran[1].read.len(), 1, "{ran:?}");
        assert!(ran[1].read[0].ends_with("\nIt's done."), "{ran:?}");
        assert!(ran[2].asked.ends_with("\nIt's done."), "{ran:?}");
        assert!(!ran[2].all().contains("wait"), "{ran:?}");
        assert_eq!(said, ["ok", "ok"]);
    }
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
        .send_inbound(&InboundParams {
            thread_id: Some("t1".into()),
            transport_meta: json!({"reply_to": {"message_id": "m1"}}),
            ..inbound("chat-dm", "c1", "who-ext", "k3", "and me")
        })
        .unwrap();
    idle(&rig);
    assert!(asked(Trust::Friend).is_none());
    let last = rig.host.person_in("chat", "c1").unwrap();
    assert_eq!(last.sender_external_id, "who-ext");
    // What is for the chat answers nothing they wrote.
    assert_eq!(last.thread_id, None);
    assert!(last.transport_meta.get("reply_to").is_none());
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

/// The turn sees the file, and can send it on by its id at any trust, also one that ran already;
/// no other chat can.
#[test]
fn a_file_goes_with_it_and_is_sent_on_by_its_id() {
    const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j8nEAAAAASUVORK5CYII=";
    for busy in [false, true] {
        let gate = Arc::<Gate>::default();
        let (seen, held) = (Arc::<Mutex<usize>>::default(), gate.clone());
        let count = seen.clone();
        let host = Arc::new(std::sync::OnceLock::<Host>::new());
        let (at, sendable) = (host.clone(), Arc::<Mutex<Vec<Vec<String>>>>::default());
        let can_send = sendable.clone();
        let run = FnRunner::new(move |req: &TurnRequest, _| {
            let mut pictures = req.media.len();
            if req.text.contains("wait") {
                held.pass();
                wait_for("the photo to join the turn", || {
                    let read = req.cancel.take_guidance();
                    pictures += read.iter().map(|(_, media)| media.len()).sum::<usize>();
                    pictures > 0
                });
            }
            *count.lock().unwrap() += pictures;
            let put = |chat| at.get().unwrap().files_put_in(&req.cancel, "chat", chat);
            assert!(put("c2").is_empty());
            let files = put("c1");
            let handed = at.get().unwrap().was_handed_files(&req.cancel);
            assert_eq!(handed, !files.is_empty());
            can_send.lock().unwrap().push(files);
            TurnReply::Text("ok".into())
        });
        let rig = rig_with(run, |_| {});
        assert!(host.set(rig.host.clone()).is_ok());
        let (client, _) = open(&rig);
        let bob = inbound("chat-dm", "c1", "bob-ext", "k1", "wait");
        if busy {
            client.send_inbound(&bob).unwrap();
            gate.wait_reached(1);
        }
        let path = rig.dir.path().join("garden.png");
        let dot = base64::engine::general_purpose::STANDARD.decode(DOT);
        std::fs::write(&path, dot.unwrap()).unwrap();
        let file = OutboundFile {
            path: path.to_string_lossy().into_owned(),
            name: None,
            mime: None,
        };
        let files = rig.host.prepare_attachments(&[file]).unwrap();
        (rig.host)
            .put_in_chat(
                "chat",
                &bob,
                (FROM, Trust::Friend),
                None,
                "p",
                "The garden.",
                &files,
            )
            .unwrap();
        gate.release();
        idle(&rig);
        // A busy chat's turn is shown it before it gets its own.
        assert_eq!(*seen.lock().unwrap(), 1 + usize::from(busy), "busy: {busy}");
        let sent = rig.store.files_sent_in("chat-dm:c1").unwrap();
        let id = sent[0]["handle"].as_str().unwrap();
        for files in sendable.lock().unwrap().iter() {
            assert_eq!(files, &[id], "busy: {busy}");
        }
        let again = rig.host.file_sent_in("chat-dm:c1", id).unwrap();
        assert_eq!(again.name.as_deref(), Some("garden.png"));
        assert!(rig.host.file_sent_in("chat-dm:c2", id).is_err());
        client.shutdown();
    }
}

#[test]
fn somebody_who_has_never_written_gets_a_turn_too() {
    for (who, trust) in [
        ("bob-ext", Trust::Friend),
        ("new@example.org", Trust::Stranger),
    ] {
        let (run, log) = runner(&Arc::default(), ok);
        let rig = rig_with(run, |_| {});
        let (client, rec) = open(&rig);
        let asked = rig.host.person_in("chat", who).unwrap();
        put(
            &rig,
            &asked,
            Trust::Family,
            "job:1:1",
            "The cake is ordered.",
        );
        idle(&rig);
        let ran = ran(&log);
        assert_eq!(ran.len(), 1, "{ran:?}");
        assert_eq!((&*ran[0].who, ran[0].trust), (who, trust));
        assert_eq!(rec.texts(), ["ok"]);
        client.shutdown();
    }
}

/// The same key with other words, or for somebody else, was answered as if it had arrived.
#[test]
fn a_key_used_for_another_message_is_refused() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    put(
        &rig,
        &dm("k0", ""),
        Trust::Family,
        "p",
        "The cake\nis ordered.",
    );
    let before = |to, text, files: &[&str]| rig.host.handed_before(to, "p", text, files);
    let (c1, cake) = (("chat", "c1"), "The cake\nis ordered.");
    assert_eq!(before(c1, cake, &[]), Ok(true));
    let file = "0123456789abcdef0123456789abcdef";
    for other in [
        before(c1, "The cake\nis late.", &[]),
        before(("chat", "c2"), cake, &[]),
        before(("mail", "c1"), cake, &[]),
        before(c1, cake, &[file]),
    ] {
        assert!(other.unwrap_err().contains("conflicts with"));
    }
    assert_eq!(
        rig.host.handed_before(("chat", "c2"), "q", cake, &[]),
        Ok(false)
    );
}

/// What an older version left for a turn that never ended is read as any other news, once.
#[test]
fn a_row_an_older_version_left_is_read_the_same_way() {
    let (run, log) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let old = "[from your session cli, for this chat; the person here didn't write it and hasn't \
               seen it. Say it in your next message, in these words where you can; if you send \
               none, it goes out as written, and if you leave it out, it comes back to you \
               later.]\nThe train is at 9.";
    let mut params = inbound("chat-dm", "c1", "alice-ext", "relay:send-1", old);
    params.transport_meta = json!({"relay": {"from": "cli", "trust": "family"}, "mode": "steer"});
    let key = "chat:chat-dm:relay:send-1";
    let payload = json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null});
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: key,
        payload: &payload,
    };
    rig.store.record_inbound(&event, 1).unwrap();
    let (client, _) = open(&rig);
    wait_for("the old row to be read", || !log.lock().unwrap().is_empty());
    idle(&rig);
    let ran = ran(&log);
    assert_eq!(ran.len(), 1, "{ran:?}");
    let read = &ran[0].asked;
    assert!(
        read.contains(HEAD) && read.contains("The train is at 9."),
        "{read}"
    );
    assert!(!read.contains("goes out as written"), "{read}");
    assert!(rig.host.was_handed("chat", "send-1").unwrap());
    client.shutdown();
}

/// Nobody hears that they were blocked when another copy has answered them.
#[test]
fn a_refused_message_another_copy_answered_is_not_told_of() {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ran = turns.clone();
    let gate = Arc::<Gate>::default();
    let g = gate.clone();
    let run = move |_: &TurnRequest, _: &mut dyn FnMut(&str)| {
        ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        g.pass();
        TurnReply::Refused {
            reason: ouro_core::Refusal::from("cyber"),
            already_sent: false,
        }
    };
    let rig = rig_with(FnRunner::new(run), |c| {
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        c.senses
            .push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    rig.host.set_copies(Arc::new(AnswersFirst));
    let (client, rec) = connect(&rig.host, "imessage", "tok-im", text_caps());
    assert!(client.wait_connected(T));
    let asked = inbound("imessage", "c1", "dana-ext", "k1", "is it done?");
    client.send_inbound(&asked).unwrap();
    gate.wait_reached(1);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(rec.texts().is_empty(), "{:?}", rec.texts());
    client.shutdown();
}

/// An iMessage chat with one person goes by two names, and its app may write either.
#[test]
fn a_chat_is_the_same_one_by_its_other_name() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, _) = open(&rig);
    let (wrote, other) = ("iMessage;-;+15550100", "any;-;+15550100");
    let wrote_in = |chat: &str, key: &str| {
        let text = inbound("chat-dm", chat, "alice-ext", key, "hi");
        client.send_inbound(&text).unwrap();
        idle(&rig);
    };
    wrote_in(wrote, "k1");
    let person = rig.host.person_in("chat", other).unwrap();
    assert_eq!(person.conversation_id, wrote);
    assert_eq!(person.sender_external_id, "alice-ext");
    put(&rig, &person, Trust::Family, "p", "It's done.");
    idle(&rig);
    let own = format!("chat-dm:{wrote}");
    assert!(rig.host.talks_in(&own, "chat", other));
    assert!(!rig.host.talks_in(&own, "chat", "any;-;+15550199"));
    assert!(!rig.host.talks_in(&own, "chat", "SMS;-;+15550100"));
    // Somebody writes under the other name too: it is still that message, and that chat.
    wrote_in(other, "k2");
    for name in [wrote, other] {
        let before = rig
            .host
            .handed_before(("chat", name), "p", "It's done.", &[]);
        assert_eq!(before, Ok(true), "{name}");
        assert!(rig.host.talks_in(&own, "chat", name));
        let now = rig.host.person_in("chat", name).unwrap();
        assert_eq!(now.conversation_id, wrote, "{name}");
    }
    client.shutdown();
}

const TWO_NAMES: [&str; 2] = ["iMessage;-;+15550100", "any;-;+15550100"];

/// A stop is read by the turn that answers, whichever name each came in under.
#[test]
fn a_chats_two_names_have_one_running_turn() {
    for (first, then) in [(0, 1), (1, 0)] {
        let gate = Arc::<Gate>::default();
        let (run, log) = runner(&gate, ok);
        let rig = rig_with(run, |_| {});
        let (client, rec) = open(&rig);
        let wrote = |chat: usize, key: &str, text: &str| {
            let text = inbound("chat-dm", TWO_NAMES[chat], "alice-ext", key, text);
            client.send_inbound(&text).unwrap();
        };
        wrote(first, "k0", "hi");
        idle(&rig);
        let asked = inbound("chat-dm", TWO_NAMES[then], "alice-ext", "", "");
        put(&rig, &asked, Trust::Family, "job:1:1", "wait: it's done");
        gate.wait_reached(1);
        wrote(then, "k1", "stop, don't tell me");
        gate.release();
        idle(&rig);
        let ran = ran(&log);
        assert_eq!(ran.len(), 2, "one queue: {ran:?}");
        assert!(ran[1].all().contains("stop, don't tell me"), "{ran:?}");
        let sent = rec.outbound.lock().unwrap();
        assert!(sent.iter().all(|o| o.conversation_id == TWO_NAMES[first]));
        drop(sent);
        client.shutdown();
    }
}

/// An older version kept messages under both names. One that waits is answered once, in the chat
/// as it goes on, and the turn there is told of one whose turn failed.
#[test]
fn what_was_kept_under_either_name_is_one_chats() {
    fn others(ran: &Ran) -> bool {
        let all = ran.all();
        all.contains("the newer one") || all.contains("hello")
    }
    let (run, log) = runner(&Arc::default(), |ran| match others(ran) {
        false => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "cut off".into(),
        },
        true => ok(ran),
    });
    let rig = rig_with(run, |c| c.max_turn_attempts = 1);
    let kept = |chat: &str, id: &str, text: &str, at: u64| {
        let params = inbound("chat-dm", chat, "alice-ext", id, text);
        let key = format!("chat:chat-dm:{id}");
        let payload =
            json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, at).unwrap();
    };
    let at = ouro_sense_sdk::now_ms() - 5_000;
    kept(TWO_NAMES[1], "k1", "the older one", at);
    kept(TWO_NAMES[0], "k2", "the newer one", at + 1);
    let attempt = SideEffectAttempt {
        idempotency_key: "out:old",
        action: ouro_sense_sdk::method::OUTBOUND,
        digest: "d",
        supports_idempotency: true,
        can_reconcile: false,
    };
    let sent = json!({"transport": "chat-dm", "conversation_id": TWO_NAMES[1],
        "text": "The oars are in the shed."});
    let store = &rig.store;
    store
        .begin_side_effect_with_payload(&attempt, &sent, None, at)
        .unwrap();
    let receipt = json!({"external_message_id": "m1", "delivered_at": at});
    store.record_receipt("out:old", &receipt, at).unwrap();
    let (client, rec) = open(&rig);
    wait_for("both to be read", || {
        let all: String = log.lock().unwrap().iter().map(Ran::all).collect();
        all.contains("the older one") && all.contains("the newer one")
    });
    idle(&rig);
    let to: Vec<String> = (rec.outbound.lock().unwrap().iter())
        .map(|o| o.conversation_id.clone())
        .collect();
    assert!(
        !to.is_empty() && to.iter().all(|chat| chat == TWO_NAMES[0]),
        "{to:?}"
    );
    let hello = inbound("chat-dm", TWO_NAMES[0], "alice-ext", "k3", "hello");
    client.send_inbound(&hello).unwrap();
    idle(&rig);
    let asked = ran(&log);
    let mut later = asked.iter().filter(|ran| others(ran));
    assert!(
        later.any(|ran| ran.all().contains("  > the older one")),
        "{asked:?}"
    );
    let told: String = log.lock().unwrap().iter().map(Ran::all).collect();
    assert!(told.contains("The oars are in the shed."), "{told}");
    client.shutdown();
}

/// Only the two names of a chat with one person are one.
#[test]
fn a_group_and_a_text_chat_keep_their_own_names() {
    let (run, _) = runner(&Arc::default(), ok);
    let rig = rig_with(run, |_| {});
    let (client, rec) = open(&rig);
    let chats = [
        "any;+;chat100",
        "iMessage;+;chat100",
        "SMS;-;+15550100",
        "any;-;+15550100",
    ];
    for (i, chat) in chats.iter().enumerate() {
        let text = inbound("chat-dm", chat, "alice-ext", &format!("k{i}"), "hi");
        client.send_inbound(&text).unwrap();
        idle(&rig);
    }
    let sent = rec.outbound.lock().unwrap();
    let to: Vec<&str> = sent.iter().map(|o| o.conversation_id.as_str()).collect();
    assert_eq!(to, chats);
    drop(sent);
    client.shutdown();
}
