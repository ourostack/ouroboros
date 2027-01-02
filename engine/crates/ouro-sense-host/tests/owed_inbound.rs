//! A message whose turn failed stays owed until something answers it, and the host makes sure
//! something does, with no new message and no one asking:
//!
//! - when the daemon starts on a new build, each chat that owes gets one turn on its newest
//!   owed message, with the earlier ones as context;
//! - a recovery turn quotes the chat's other owed messages and answers by default;
//! - any later turn in the chat is shown them first;
//! - a message that was given up is tried again by itself, ever more rarely, until it is answered
//!   or the agent leaves it;
//! - the owner's turns are told of a chat that has owed for more than ten minutes.
//!
//! The first test has a group whose stored history makes every turn fail from 15:00, a fix installed
//! at 17:00, and the owed messages answered by the new build without any new message from the group.

use crate::common::*;
use ouro_arc::{ArcStore, InboundEvent, SideEffectAttempt};
use ouro_core::exec::{CancelToken, Clock, ManualClock, SeqRng, ToolCall, Trust};
use ouro_core::policy::{ApprovalCheckpoint, ApprovalStore};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::contacts::{Card, Contacts};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts, OWED_WINDOW_MS, owed_orientation};
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, TurnReply, TurnRequest, TurnRunner, Wrote,
};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::{Arc, Mutex, mpsc};

/// 2026-12-20T15:00:00Z, when the group's first message failed.
const T15: u64 = 1_797_778_800_000;
const HOUR: u64 = 60 * 60 * 1000;
const KIT: &str = "kit@example.test";
const OWNER_CHAT: &str = "dm;-;owner";
const GROUP: &str = "group;+;book-club";

/// The refusal a poisoned stored history earned every turn in the group.
const POISONED: &str = "turn failed: provider refused the request: [stored history item 41] \
                        HTTP 400: messages.41.content.0: text content blocks must be non-empty";

type Seen = Arc<Mutex<Vec<TurnRequest>>>;

/// A model on a build that can't get past the group's stored history: every turn there fails,
/// the recovery turn too (the build before #2763 had none, and its notice is all the owner got).
fn poisoned_build() -> (Arc<FnRunner>, Seen) {
    model(|req| {
        if req.session_id.contains(GROUP) {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        } else {
            TurnReply::Text(format!("echo: {}", req.text))
        }
    })
}

/// A model on the build with the fix: it answers everything.
fn fixed_build() -> (Arc<FnRunner>, Seen) {
    model(|req| {
        if req.text.contains("[harness: owed]") {
            TurnReply::Text(
                "Sorry Juno, I'm here: yes, Thursday works for the reading list.".into(),
            )
        } else {
            TurnReply::Text(format!("echo: {}", req.text))
        }
    })
}

fn model(
    reply: impl Fn(&TurnRequest) -> TurnReply + Send + Sync + 'static,
) -> (Arc<FnRunner>, Seen) {
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let runner = FnRunner::new(move |req, _| {
        kept.lock().unwrap().push(req.clone());
        reply(req)
    });
    (runner, seen)
}

fn unreachable_model() -> TurnReply {
    TurnReply::Failed {
        retryable: true,
        outage: true,
        detail: "provider unavailable: connection refused".into(),
    }
}

struct Daemon {
    rig: Rig,
    clock: Arc<ManualClock>,
}

/// A host on `build`, on the bundle in `dir` (a fresh one when `None`), as the daemon starts.
fn start(
    dir: Option<tempfile::TempDir>,
    build: &str,
    runner: Arc<dyn TurnRunner>,
    now_ms: u64,
) -> Daemon {
    start_with(dir, build, runner, now_ms, |_| {})
}

fn start_with(
    dir: Option<tempfile::TempDir>,
    build: &str,
    runner: Arc<dyn TurnRunner>,
    now_ms: u64,
    tweak: impl FnOnce(&mut HostConfig),
) -> Daemon {
    let dir = dir.unwrap_or_else(|| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("staging")).unwrap();
        dir
    });
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut cfg: HostConfig = config(dir.path());
    cfg.outage_replay.tick = None;
    cfg.build = build.into();
    tweak(&mut cfg);
    let clock = Arc::new(ManualClock::new(now_ms));
    let sink = Arc::new(MemorySink::default());
    let mut people = friends();
    people.push(friend("juno", Trust::Friend, "chat-dm", "juno-ext"));
    people.push(friend("kit", Trust::Friend, "imessage-handle", KIT));
    let mut grouped = friend("g-1", Trust::Acquaintance, "imessage-handle", GROUPED);
    let group = friend("g-1", Trust::Acquaintance, "imessage-handle", "group:g1");
    grouped.external_ids.extend(group.external_ids);
    people.push(grouped);
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(StaticFriends(people)),
        runner,
        clock: clock.clone(),
        telemetry: sink.clone(),
    });
    Daemon {
        rig: Rig {
            dir,
            host,
            store,
            sink,
        },
        clock,
    }
}

/// Stops the daemon (its sense goes with it) and hands back its bundle.
fn stop(d: Daemon, client: SenseClient) -> tempfile::TempDir {
    client.shutdown();
    d.rig.host.shutdown();
    d.rig.dir
}

fn connected(d: &Daemon) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&d.rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    (client, rec)
}

fn in_group(key: &str, from: &str, text: &str) -> InboundParams {
    let mut p = inbound("chat-dm", GROUP, from, key, text);
    p.transport_meta = json!({
        "is_group": true,
        "chat_name": "Book club",
        "participants": ["alice-ext", "juno-ext"],
        "message_id": key,
    });
    p
}

fn sent_to(rec: &Recorder, conversation: &str) -> Vec<String> {
    rec.outbound
        .lock()
        .unwrap()
        .iter()
        .filter(|o| o.conversation_id == conversation)
        .map(|o| o.text.clone())
        .collect()
}

fn send(d: &Daemon, client: &SenseClient, p: &InboundParams) {
    client.send_inbound(p).unwrap();
    assert!(d.rig.host.wait_idle(T));
}

fn owed(d: &Daemon) -> Vec<(String, usize)> {
    let now = d.clock.now_ms();
    d.rig
        .store
        .owed_inbound(now.saturating_sub(OWED_WINDOW_MS))
        .unwrap()
        .into_iter()
        .map(|c| (c.conversation_id, c.messages.len()))
        .collect()
}

fn owed_turns(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| r.text.contains("[harness: owed]"))
        .map(|r| r.text.clone())
        .collect()
}

#[test]
fn a_group_left_unanswered_answers_itself_once_the_fix_is_installed() {
    // 15:00: the group's history is poisoned; Juno writes twice and nothing gets through.
    let (runner, _) = poisoned_build();
    let d = start(None, "v1+broken", runner, T15);
    let (client, rec) = connected(&d);
    send(
        &d,
        &client,
        &inbound("chat-dm", OWNER_CHAT, "alice-ext", "o1", "hi"),
    );
    send(
        &d,
        &client,
        &in_group(
            "e1",
            "juno-ext",
            "Can you look at the reading list before Thursday?",
        ),
    );
    d.clock.advance(10 * 60 * 1000);
    send(&d, &client, &in_group("e2", "juno-ext", "Slugger?"));
    assert!(sent_to(&rec, GROUP).is_empty(), "nothing reached the group");
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)], "both messages are owed");

    // An hour later the same build has tried again, and it failed the same way.
    let dir = stop(d, client);
    let (runner, _) = poisoned_build();
    let d = start(Some(dir), "v1+broken", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty());
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);

    // 17:00: the fix is installed and the daemon restarts. No one writes in the group.
    let dir = stop(d, client);
    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2+fixed", runner, T15 + 2 * HOUR);
    let (client, rec) = connected(&d);
    wait_for("the group answered", || sent_to(&rec, GROUP).len() == 1);
    assert!(d.rig.host.wait_idle(T));

    assert_eq!(
        sent_to(&rec, GROUP),
        ["Sorry Juno, I'm here: yes, Thursday works for the reading list."],
        "one answer, in the agent's own words, with no new message from the group"
    );
    let turns = owed_turns(&seen);
    assert_eq!(turns.len(), 1, "one turn for the chat, not one per message");
    for part in [
        "never got an answer",
        "build v2+fixed",
        "- 2 h ago, juno:\n  > Can you look at the reading list before Thursday?",
        "- 110 min ago, juno:\n  > Slugger?",
        "Answering is the default.",
    ] {
        assert!(
            turns[0].contains(part),
            "{part:?} missing from {}",
            turns[0]
        );
    }
    let replay_ran_on_history = seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.text.contains("[harness: owed]") && !r.clean_context);
    assert!(
        replay_ran_on_history,
        "it runs on the chat's (now fixed) history"
    );
    assert!(owed(&d).is_empty(), "nothing is owed any more");
    assert!(d.rig.sink.events().iter().any(|e| e.name == "owed_replay"));

    // Another restart, even on a newer build, has nothing to answer.
    let dir = stop(d, client);
    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v3+later", runner, T15 + 3 * HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty());
    assert!(owed_turns(&seen).is_empty());
    stop(d, client);
}

#[test]
fn a_recovery_turn_that_answered_with_send_message_settles_the_chat() {
    let (runner, _) = model(|req| {
        if req.clean_context {
            return TurnReply::Sent;
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("s1", "juno-ext", "A question"));
    assert!(sent_to(&rec, GROUP).is_empty(), "its own send said it");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The turn said "on it" and failed, and its recovery sent the answer. The message is settled only
/// if that answer is known to have arrived.
#[test]
fn a_recovery_answer_that_may_not_have_arrived_leaves_the_message_owed() {
    for arrive in [vec![true], vec![false], vec![false, true]] {
        let lost = arrive.contains(&false);
        let (runner, _) = model(|req| match req.clean_context {
            true => TurnReply::Sent,
            false => refused_outright(),
        });
        runner
            .wrote
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *runner.sends_arrive.lock().unwrap() = arrive;
        let d = start(None, "v1", runner, T15);
        let (client, _) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        assert_eq!(owed(&d).is_empty(), !lost);
        stop(d, client);
    }
}

/// The same for a later build's try, where every message it sent has to have arrived. One that may
/// not have is asked about once on each build, never again and again.
#[test]
fn a_later_answer_that_may_not_have_arrived_leaves_the_message_owed() {
    for arrive in [vec![true], vec![false], vec![false, true]] {
        let lost = arrive.contains(&false);
        let d = start(None, "v1", model(|_| refused_outright()).0, T15);
        let (client, _) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        let mut dir = stop(d, client);
        for build in ["v2", "v3"] {
            let (runner, seen) = model(|_| TurnReply::Sent);
            *runner.sends_arrive.lock().unwrap() = arrive.clone();
            let d = start(Some(dir), build, runner, T15 + HOUR);
            let (client, _) = connected(&d);
            assert!(d.rig.host.wait_idle(T));
            over(&d, 3 * HOUR);
            let tries = usize::from(lost || build == "v2");
            assert_eq!(owed_turns(&seen).len(), tries, "{build}, lost: {lost}");
            assert_eq!(owed(&d).is_empty(), !lost, "{build}");
            dir = stop(d, client);
        }
    }
}

#[test]
fn a_recovery_turn_quotes_the_chats_other_owed_messages_and_answers_by_default() {
    // The recovery turn fails on the first message, then answers on the second.
    let recoveries = Arc::new(Mutex::new(0));
    let count = recoveries.clone();
    let (runner, seen) = model(move |req| {
        if !req.session_id.contains(GROUP) {
            return TurnReply::Text("ok".into());
        }
        if req.clean_context {
            let mut n = count.lock().unwrap();
            *n += 1;
            if *n == 1 {
                return TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: POISONED.into(),
                };
            }
            return TurnReply::Text("Both answered.".into());
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "First question"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(60_000);
    send(&d, &client, &in_group("e2", "juno-ext", "Second question"));

    assert_eq!(sent_to(&rec, GROUP), ["Both answered."]);
    let brief = seen
        .lock()
        .unwrap()
        .iter()
        .rfind(|r| r.clean_context)
        .unwrap()
        .text
        .clone();
    for part in [
        "> Second question",
        "Earlier messages in this chat that also went unanswered because turns failed, oldest \
         first:\n- 1 min ago, juno:\n  > First question",
        "answering is the default, in a group too",
        "the person still needs their answer",
    ] {
        assert!(brief.contains(part), "{part:?} missing from {brief}");
    }
    assert!(owed(&d).is_empty(), "the recovery settled the chat");
    stop(d, client);
}

/// A turn that answers several owed messages has one address, so it names a thread only when they
/// all answer the same message.
#[test]
fn an_owed_turn_names_a_thread_only_when_every_message_is_in_it() {
    for (first, newest, address) in [
        (None, Some("t1"), None),
        (Some("t1"), None, None),
        (Some("t1"), Some("t2"), None),
        (Some("t1"), Some("t1"), Some("m2")),
    ] {
        let d = start(None, "v1", poisoned_build().0, T15);
        let (client, _) = connected(&d);
        for (key, id, thread) in [("e1", "m1", first), ("e2", "m2", newest)] {
            let mut p = in_group(key, "juno-ext", "Still there?");
            p.transport_meta["message_id"] = json!(id);
            if let Some(thread) = thread {
                p.transport_meta["reply_to"] = json!({"message_id": thread});
            }
            send(&d, &client, &p);
        }
        assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);
        let dir = stop(d, client);

        let (runner, seen) = fixed_build();
        let d = start(Some(dir), "v2", runner, T15 + HOUR);
        let (client, rec) = connected(&d);
        wait_for("answered", || sent_to(&rec, GROUP).len() == 1);
        let to = seen.lock().unwrap().last().unwrap().reply_to.clone();
        let to = to.expect("the chat can be written to");
        assert_eq!(to.in_reply_to.as_deref(), address, "{first:?} {newest:?}");
        assert_eq!(to.message_id.as_deref(), Some("m2"));
        stop(d, client);
    }
}

#[test]
fn a_later_turn_in_the_chat_is_shown_its_owed_messages_and_answers_them() {
    let (runner, seen) = model(|req| {
        if !req.text.starts_with("[harness: owed]") || req.clean_context {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        } else {
            TurnReply::Text("answered".into())
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    // Written in a thread, which its answer goes back to.
    let mut first = in_group("e1", "juno-ext", "please break");
    first.transport_meta["message_id"] = json!("m1");
    first.transport_meta["reply_to"] = json!({"message_id": "m0"});
    send(&d, &client, &first);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(5 * 60_000);
    send(&d, &client, &in_group("e2", "juno-ext", "hello again"));

    assert_eq!(sent_to(&rec, GROUP), ["answered"]);
    let last = seen.lock().unwrap().last().unwrap().text.clone();
    assert!(
        last.starts_with(
            "[harness: owed] Before the message below, these earlier messages in this chat never \
             got an answer that is known to have arrived:\n- 5 min ago, juno:\n  > [message m1, replying to message m0]\n  \
             > please break\n"
        ),
        "{last}"
    );
    assert!(last.ends_with("\n\nhello again"), "{last}");
    // The turn knows which journaled message it answers, so what came before it is told apart.
    let key = seen.lock().unwrap().last().unwrap().inbound_key.clone();
    assert!(
        key.as_deref().is_some_and(|k| k.ends_with(":e2")),
        "{key:?}"
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn recovery_does_not_settle_a_follow_up_whose_question_was_cut_off() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            return TurnReply::Text("I answered the paste.".into());
        }
        if req.text.contains("[harness: owed]") {
            return TurnReply::Text("Here is the answer.".into());
        }
        started_tx.send(()).unwrap();
        continue_rx.lock().unwrap().recv_timeout(T).unwrap();
        req.cancel.take_steering();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    client
        .send_inbound(&in_group("paste", "juno-ext", "A long paste"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();

    let question = format!("{} What was the answer?", "paste ".repeat(500));
    client
        .send_inbound(&in_group("question", "juno-ext", &question))
        .unwrap();
    client
        .send_inbound(&in_group("short-question", "juno-ext", "Which day works?"))
        .unwrap();
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));

    let brief = seen
        .lock()
        .unwrap()
        .iter()
        .find(|request| request.clean_context)
        .unwrap()
        .text
        .clone();
    assert!(brief.contains("That turn had also read this"));
    assert!(brief.contains("Which day works?"));
    assert!(!brief.contains("What was the answer?"));
    assert_eq!(
        d.rig
            .store
            .owed_in_chat("chat-dm", GROUP, 0)
            .unwrap()
            .iter()
            .map(|message| message.inbound_key.as_str())
            .collect::<Vec<_>>(),
        ["chat:chat-dm:question"],
        "a recovery answer to the visible prefix must not settle the cut-off question"
    );
    assert_eq!(sent_to(&rec, GROUP), ["I answered the paste."]);
    let joined = |id: &str| {
        let key = format!("chat:chat-dm:{id}");
        d.rig.store.joined_turn(&key).unwrap().is_some()
    };
    assert!(joined("short-question") && !joined("question"));
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(
        owed_turns(&seen)
            .last()
            .unwrap()
            .contains("What was the answer?"),
        "the retry must see the question, not only the paste"
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_message_read_while_the_recovery_runs_is_settled_by_its_answer() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            started_tx.send(()).unwrap();
            continue_rx.lock().unwrap().recv_timeout(T).unwrap();
            assert_eq!(req.cancel.take_steering().len(), 1);
            return TurnReply::Text("Yes to both.".into());
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    client
        .send_inbound(&in_group("first", "juno-ext", "Is it on?"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();
    client
        .send_inbound(&in_group("during", "juno-ext", "Can I come?"))
        .unwrap();
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP), ["Yes to both."]);
    assert!(owed(&d).is_empty());
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen).is_empty());
    stop(d, client);
}

#[test]
fn a_silent_recovery_does_not_mark_a_cut_follow_up_unanswered() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, _) = model(move |req| {
        if req.clean_context {
            return TurnReply::Silent;
        }
        started_tx.send(()).unwrap();
        continue_rx.lock().unwrap().recv_timeout(T).unwrap();
        req.cancel.take_steering();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    client
        .send_inbound(&in_group("silent-paste", "juno-ext", "A paste"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();
    client
        .send_inbound(&in_group(
            "silent-question",
            "juno-ext",
            &"paste ".repeat(500),
        ))
        .unwrap();
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    let key = "chat:chat-dm:silent-question";
    assert!(
        d.rig
            .store
            .owed_in_chat("chat-dm", GROUP, 0)
            .unwrap()
            .iter()
            .any(|message| message.inbound_key == key)
    );
    assert!(!d.rig.store.flag(&format!("unanswered:{key}")).unwrap());
    assert!(!d.rig.store.left_unanswered("v1", key).unwrap());
    stop(d, client);
}

#[test]
fn an_older_long_owed_message_waits_until_its_own_complete_retry() {
    let (runner, seen) = model(|_| TurnReply::Text("Here are the answers.".into()));
    let d = start(None, "v1", runner, T15);
    for (n, text) in [
        format!("{} Hidden question?", "paste ".repeat(500)),
        "A short question?".into(),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("chat:chat-dm:long-{n}");
        let params = in_group(&format!("long-{n}"), "juno-ext", &text);
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        d.rig.store.record_inbound(&event, T15 + n as u64).unwrap();
        d.rig.store.begin_turn(&key, 1, T15 + n as u64).unwrap();
        d.rig.store.fail_turn(&key, "failed", 1).unwrap();
    }
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let turns = owed_turns(&seen);
    assert_eq!(turns.len(), 1);
    assert!(!turns[0].contains("Hidden question?"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    let turns = owed_turns(&seen);
    assert_eq!(turns.len(), 2);
    assert!(turns[1].contains("Hidden question?"));
    assert!(owed(&d).is_empty());
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed_turns(&seen).len(), 2);
    stop(d, client);
}

#[test]
fn a_long_opening_question_is_retried_whole_after_recovery() {
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Text("I saw the paste.".into())
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text("Here is the answer.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    let text = format!("{} Opening question?", "paste ".repeat(500));
    send(&d, &client, &in_group("opening", "juno-ext", &text));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(
        owed_turns(&seen)
            .last()
            .unwrap()
            .contains("Opening question?")
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The turn had read the whole of it and said it was on it. That promise doesn't let its recovery,
/// which is shown only the start, answer for the rest.
#[test]
fn a_long_question_the_turn_only_promised_to_answer_is_retried_whole() {
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Text("I saw the paste.".into())
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text("Here is the answer.".into())
        } else {
            refused_outright()
        }
    });
    runner.words.lock().unwrap().text = "On it, one moment.".into();
    runner
        .wrote
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    let text = format!("{} Opening question?", "paste ".repeat(500));
    send(&d, &client, &in_group("opening", "juno-ext", &text));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    over(&d, HOUR);
    let tries = owed_turns(&seen);
    assert_eq!(tries.len(), 1);
    assert!(tries[0].contains("Opening question?"));
    assert!(tries[0].contains("On it, one moment."));
    assert_eq!(
        sent_to(&rec, GROUP),
        ["I saw the paste.", "Here is the answer."]
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_quick_burst_quotes_the_question_apart_from_the_paste() {
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Text("I answered the question.".into())
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text("I read the paste.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start_with(None, "v1", runner, T15, |cfg| cfg.settle_ms = 3_000);
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    let (client, _) = connect(&d.rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    client
        .send_inbound(&in_group("burst-paste", "juno-ext", &"paste ".repeat(500)))
        .unwrap();
    client
        .send_inbound(&in_group("burst-question", "juno-ext", "Burst question?"))
        .unwrap();
    assert!(d.rig.host.wait_idle(T));
    let recovery = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.clean_context)
        .unwrap()
        .text
        .clone();
    assert!(recovery.contains("Burst question?"));
    assert!(!recovery.contains("while it worked"));
    assert_eq!(
        d.rig
            .store
            .owed_in_chat("chat-dm", GROUP, 0)
            .unwrap()
            .iter()
            .map(|m| m.inbound_key.as_str())
            .collect::<Vec<_>>(),
        ["chat:chat-dm:burst-paste"]
    );
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(owed(&d).is_empty());
    stop(d, client);
}

fn recovery_of(seen: &Seen) -> String {
    let seen = seen.lock().unwrap();
    seen.iter().find(|r| r.clean_context).unwrap().text.clone()
}

/// Puts `texts` in the journal as messages that `asked`, whose turn had begun, had read before the
/// host stopped.
fn stopped_while_reading(d: &Daemon, texts: &[(&str, InboundParams)]) {
    let store = &d.rig.store;
    for (n, (id, params)) in (0..).zip(texts) {
        let key = format!("chat:chat-dm:{id}");
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        store.record_inbound(&event, T15 + n).unwrap();
        if *id == "asked" {
            store.begin_turn(&key, 3, T15).unwrap();
        } else {
            store.join_turn("chat:chat-dm:asked", &key, T15).unwrap();
        }
    }
}

/// A burst tried again after a restart fails for good. Its recovery is given each message in its
/// own words, a captioned photo's too, and only the paste, which was cut, stays owed.
#[test]
fn a_burst_tried_again_quotes_each_message_in_its_own_words() {
    let (runner, seen) = model(|req| match req.clean_context {
        true => TurnReply::Text("At six.".into()),
        false => refused_outright(),
    });
    let d = start(None, "v1", runner, T15);
    let mut menu = in_group("menu", "juno-ext", "Is this the menu?");
    menu.transport_meta["attachment_errors"] = json!([{"name": "menu.png", "reason": "too big"}]);
    let paste = in_group("paste", "juno-ext", &"paste ".repeat(500));
    let mut asked = in_group("asked", "juno-ext", "When do we eat?");
    asked.transport_meta["attachment_errors"] = json!([{"name": "door.png", "reason": "too big"}]);
    stopped_while_reading(&d, &[("asked", asked), ("menu", menu), ("paste", paste)]);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let brief = recovery_of(&seen);
    for words in [
        "> When do we eat?",
        "door.png",
        "> Is this the menu?",
        "menu.png",
    ] {
        assert_eq!(brief.matches(words).count(), 1, "{words}: {brief}");
    }
    assert_eq!(sent_to(&rec, GROUP), ["At six."]);
    let left = d.rig.store.owed_in_chat("chat-dm", GROUP, 0).unwrap();
    let left: Vec<_> = left.iter().map(|m| m.inbound_key.as_str()).collect();
    assert_eq!(left, ["chat:chat-dm:paste"]);
    stop(d, client);
}

/// The host stops while a recovery that was shown only the start of a follow-up is still at work.
/// A turn that starts over has both, so the follow-up gets no turn of its own. One that goes on
/// from saved steps may have only what the recovery was shown, so there it does.
#[test]
fn a_restart_before_a_recovery_answered_answers_a_cut_follow_up_whole() {
    for goes_on in [false, true] {
        let (runner, seen) = model(|_| TurnReply::Text("Friday.".into()));
        let saved = &runner.goes_on;
        saved.store(goes_on, std::sync::atomic::Ordering::SeqCst);
        let d = start(None, "v1", runner, T15);
        let long = format!("{} Which day?", "paste ".repeat(500));
        let asked = in_group("asked", "juno-ext", "Is it on?");
        let long = in_group("long", "juno-ext", &long);
        stopped_while_reading(&d, &[("asked", asked), ("long", long)]);
        let (turn, cut) = ("chat:chat-dm:asked", ["chat:chat-dm:long".to_string()]);
        d.rig.store.note_turn_error(turn, POISONED).unwrap();
        d.rig.store.note_cut(turn, &cut, T15).unwrap();
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        let turns = seen.lock().unwrap().clone();
        assert_eq!(turns.len(), 1 + usize::from(goes_on), "{turns:?}");
        assert!(turns[0].text.contains("Is it on?"));
        assert_eq!(turns[0].text.contains("Which day?"), !goes_on);
        assert!(turns.last().unwrap().text.contains("Which day?"));
        assert_eq!(sent_to(&rec, GROUP).len(), turns.len());
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

/// The same, when the message cut was the one the turn answers: a turn that goes on from what the
/// recovery saved answers only its start, so all of it is asked about again.
#[test]
fn a_restart_before_a_recovery_answered_leaves_its_own_cut_message_owed() {
    let (runner, seen) = model(|_| TurnReply::Text("Friday.".into()));
    let saved = &runner.goes_on;
    saved.store(true, std::sync::atomic::Ordering::SeqCst);
    let d = start(None, "v1", runner, T15);
    let long = format!("{} Which day?", "paste ".repeat(500));
    stopped_while_reading(&d, &[("asked", in_group("asked", "juno-ext", &long))]);
    let turn = "chat:chat-dm:asked";
    d.rig.store.note_turn_error(turn, POISONED).unwrap();
    d.rig.store.note_cut(turn, &[turn.into()], T15).unwrap();
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    let again = owed_turns(&seen);
    assert_eq!(again.len(), 1);
    assert!(again[0].contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP).len(), 2);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The same, when the host stops again once that turn's answer is out and before it is settled.
#[test]
fn a_restart_after_a_cut_message_was_answered_asks_about_all_of_it() {
    let (runner, seen) = model(|_| TurnReply::Text("Friday.".into()));
    let d = start(None, "v1", runner, T15);
    let long = format!("{} Which day?", "paste ".repeat(500));
    stopped_while_reading(&d, &[("asked", in_group("asked", "juno-ext", &long))]);
    let turn = "chat:chat-dm:asked";
    let store = &d.rig.store;
    store.note_cut(turn, &[turn.into()], T15).unwrap();
    let answer = "out:chat:chat-dm:asked:1";
    let attempt = SideEffectAttempt {
        idempotency_key: answer,
        action: "sense.outbound",
        digest: "d",
        supports_idempotency: true,
        can_reconcile: false,
    };
    store.begin_side_effect(&attempt, T15).unwrap();
    store
        .record_receipt(answer, &json!({"message_id": "m1"}), T15)
        .unwrap();
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let turns = seen.lock().unwrap().clone();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert!(turns[0].text.contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP), ["Friday."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The same, when the host stays up and only a later replay settles the turn.
#[test]
fn a_cut_message_settled_by_a_later_replay_is_asked_about_without_a_reconnect() {
    let (runner, seen) = model(|req| match req.text.contains("[harness: owed]") {
        true => TurnReply::Text("Friday.".into()),
        false => TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: "busy".into(),
        },
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    let long = format!("{} Which day?", "paste ".repeat(500));
    send(&d, &client, &in_group("asked", "juno-ext", &long));
    let turn = "chat:chat-dm:asked";
    let store = &d.rig.store;
    store.note_cut(turn, &[turn.into()], T15).unwrap();
    let answer = "out:chat:chat-dm:asked:1";
    let attempt = SideEffectAttempt {
        idempotency_key: answer,
        action: "sense.outbound",
        digest: "d",
        supports_idempotency: true,
        can_reconcile: false,
    };
    store.begin_side_effect(&attempt, T15).unwrap();
    store
        .record_receipt(answer, &json!({"message_id": "m1"}), T15)
        .unwrap();
    d.clock.advance(HOUR);
    assert_eq!(d.rig.host.poll_outage_replays(), 0, "it has its answer");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    d.clock.advance(HOUR);
    assert_eq!(d.rig.host.poll_outage_replays(), 1);
    assert!(d.rig.host.wait_idle(T));
    let again = owed_turns(&seen);
    assert_eq!(again.len(), 1);
    assert!(again[0].contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP), ["Friday."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn recovery_of_a_failed_full_retry_does_not_repeat_the_answer() {
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Text("Answer from recovery.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    let key = "chat:chat-dm:retry-long";
    let text = format!("{} Retry question?", "paste ".repeat(500));
    let params = in_group("retry-long", "juno-ext", &text);
    let payload = json!({"sense_id": "chat", "key": key, "params": params});
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: key,
        payload: &payload,
    };
    d.rig.store.record_inbound(&event, T15).unwrap();
    d.rig.store.begin_turn(key, 1, T15).unwrap();
    d.rig.store.fail_turn(key, "failed", 1).unwrap();
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen)[0].contains("Retry question?"));
    // It answers for the message, so it is shown the end of it too.
    let brief = recovery_of(&seen);
    assert!(brief.contains("Retry question?"), "{brief}");
    assert!(brief.contains("> [the middle is left out here]"), "{brief}");
    assert!(brief.matches("paste").count() < 400, "{brief}");
    assert_eq!(sent_to(&rec, GROUP), ["Answer from recovery."]);
    assert!(owed(&d).is_empty());
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    stop(d, client);
}

/// The recovery writes with `send_message`, knowing only how a follow-up starts, and then fails too.
#[test]
fn a_recovery_that_writes_and_fails_leaves_a_cut_follow_up_owed() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let host: Arc<Mutex<Option<Host>>> = Arc::default();
    let recovering = host.clone();
    let wrote = Arc::new(Mutex::new(None::<Arc<FnRunner>>));
    let writes = wrote.clone();
    let (runner, _) = model(move |req| {
        if req.clean_context {
            let host = recovering.lock().unwrap().clone().unwrap();
            host.turn_wrote(&format!("chat-dm:{GROUP}"));
            let runner = writes.lock().unwrap().clone().unwrap();
            runner
                .wrote
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else {
            started_tx.send(()).unwrap();
            continue_rx.lock().unwrap().recv_timeout(T).unwrap();
            req.cancel.take_steering();
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    *wrote.lock().unwrap() = Some(runner.clone());
    let d = start(None, "v1", runner, T15);
    *host.lock().unwrap() = Some(d.rig.host.clone());
    let (client, _) = connected(&d);
    client
        .send_inbound(&in_group("short", "juno-ext", "Is it on?"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();
    let text = format!("{} Which day?", "paste ".repeat(500));
    client
        .send_inbound(&in_group("long", "juno-ext", &text))
        .unwrap();
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    let left = d.rig.store.owed_in_chat("chat-dm", GROUP, 0).unwrap();
    let left: Vec<_> = left.iter().map(|m| m.inbound_key.as_str()).collect();
    assert_eq!(left, ["chat:chat-dm:short", "chat:chat-dm:long"]);
    // Nor does a restart take the turn's answer for one to it.
    let joined = d.rig.store.joined_turn("chat:chat-dm:long").unwrap();
    assert_eq!(joined, None);
    host.lock().unwrap().take();
    wrote.lock().unwrap().take();
    stop(d, client);
}

/// The model refuses the recovery, which knows only how a follow-up starts.
#[test]
fn a_refused_recovery_leaves_a_cut_follow_up_owed() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            return TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            };
        }
        if req.text.contains("[harness: owed]") {
            return TurnReply::Text("Friday.".into());
        }
        started_tx.send(()).unwrap();
        continue_rx.lock().unwrap().recv_timeout(T).unwrap();
        req.cancel.take_steering();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    client
        .send_inbound(&in_group("asked", "juno-ext", "Is it on?"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();
    let long = format!("{} Which day?", "paste ".repeat(500));
    for (id, text) in [("short", "And where?"), ("long", &long)] {
        client
            .send_inbound(&in_group(id, "juno-ext", text))
            .unwrap();
    }
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    let left = d.rig.store.owed_in_chat("chat-dm", GROUP, 0).unwrap();
    let left: Vec<_> = left.iter().map(|m| m.inbound_key.as_str()).collect();
    assert_eq!(left, ["chat:chat-dm:long"]);
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen).last().unwrap().contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "Friday.");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The refused recovery had read news too, so each message gets a turn that reads it alone and
/// whole. That turn has the answer to a cut one, so it isn't asked about again.
#[test]
fn a_cut_follow_up_read_again_alone_is_answered_once() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            return TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            };
        }
        if req.text.contains("Which day?") {
            return TurnReply::Text("Friday.".into());
        }
        if !req.text.contains("Is it on?") || started_tx.send(()).is_err() {
            return TurnReply::Text("Noted.".into());
        }
        let Ok(()) = continue_rx.lock().unwrap().recv_timeout(T) else {
            return TurnReply::Text("Yes.".into());
        };
        req.cancel.take_steering();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    client
        .send_inbound(&in_group("asked", "juno-ext", "Is it on?"))
        .unwrap();
    started_rx.recv_timeout(T).unwrap();
    let long = format!("{} Which day?", "paste ".repeat(500));
    client
        .send_inbound(&in_group("long", "juno-ext", &long))
        .unwrap();
    let (asked, trust) = (in_group("", "juno-ext", ""), Trust::Friend);
    (d.rig.host)
        .put_in_chat(
            "chat",
            &asked,
            ("scheduled:job-1", trust),
            None,
            "job:1:1",
            "news",
        )
        .unwrap();
    continue_tx.send(()).unwrap();
    drop(continue_tx);
    assert!(d.rig.host.wait_idle(T));
    assert!(owed(&d).is_empty());
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen).is_empty());
    let sent = sent_to(&rec, GROUP);
    assert_eq!(
        sent.iter().filter(|s| *s == "Friday.").count(),
        1,
        "{sent:?}"
    );
    stop(d, client);
}

/// The host wrote down that a given-up message is to be read again alone, and stopped before it
/// wrote down the refusal. Nothing replays the given-up one, so only the copy may be owed.
#[test]
fn a_message_to_be_read_again_alone_is_owed_only_there() {
    let (runner, _) = model(|_| refused_outright());
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    let key = "chat:chat-dm:e1";
    let payload = d.rig.store.find_payload(sql, &[key]).unwrap().unwrap();
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: &format!("{key}#alone"),
        payload: &payload,
    };
    d.rig
        .store
        .record_inbound(&event, d.clock.now_ms())
        .unwrap();
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The recovery, which knows only how the message starts, asks for approval. While its card can
/// still be answered, that turn may answer the message, so no try does.
#[test]
fn a_cut_message_waits_while_the_card_its_recovery_left_can_be_answered() {
    let expires_at_ms = T15 + 5 * HOUR;
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: "Run `book_room`".into(),
                min_trust: Trust::Friend,
                expires_at_ms,
            })
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text("Friday.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    let long = format!("{} Which day?", "paste ".repeat(500));
    send(&d, &client, &in_group("long", "juno-ext", &long));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    over(&d, 4 * HOUR);
    assert!(owed_turns(&seen).is_empty(), "the card is still open");
    over(&d, 3 * HOUR);
    assert!(owed_turns(&seen).last().unwrap().contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "Friday.");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// Two recoveries in one chat each leave a card. Each card holds its own message, for as long as
/// that card is open.
#[test]
fn every_open_card_holds_its_own_message() {
    let (runner, seen) = model(move |req| {
        let second = req.text.contains("Which hall?");
        if req.clean_context {
            let n = if second { 2 } else { 1 };
            TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: format!("cp{n}"),
                digest: format!("dig{n}"),
                summary: format!("Run `book_room` {n}"),
                min_trust: Trust::Friend,
                expires_at_ms: T15 + (2 + 3 * n) * HOUR,
            })
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text(if second { "The east hall." } else { "Friday." }.into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    for (id, asks) in [("day", "Which day?"), ("hall", "Which hall?")] {
        let long = format!("{asks} {}", "paste ".repeat(500));
        send(&d, &client, &in_group(id, "juno-ext", &long));
    }
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);
    over(&d, 4 * HOUR);
    assert!(owed_turns(&seen).is_empty(), "both cards are still open");
    over(&d, 2 * HOUR + HOUR / 2);
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "Friday.");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    over(&d, 4 * HOUR);
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "The east hall.");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The chat refused part of what that card asks to run, so no yes to it counts. The next turn
/// there is told of the message, which would otherwise wait for a card that nobody can approve.
#[test]
fn a_card_that_was_not_shown_whole_holds_no_message_back() {
    let steps: String = (0..900).map(|n| format!("step{n} ")).collect();
    let call = ToolCall {
        id: "call-1".into(),
        name: "book_room".into(),
        input: json!({"steps": steps}),
    };
    let chat = format!("chat-dm:{GROUP}");
    let rng = SeqRng::default();
    let cp = ApprovalCheckpoint::new(&rng, "testagent", &chat, &call, T15, 5 * HOUR, 0, vec![]);
    let prompt = ApprovalPrompt {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        summary: "Run `book_room`".into(),
        min_trust: Trust::Friend,
        expires_at_ms: cp.expires_at_ms,
    };
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            TurnReply::NeedsApproval(prompt.clone())
        } else if req.text.contains("Which hall?") {
            TurnReply::Text("Friday, in the east hall.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    d.rig.store.put(&cp).unwrap();
    let (client, rec) = connected(&d);
    let sense = Arc::downgrade(&rec);
    *rec.during.lock().unwrap() = Some(Box::new(move || {
        let rec = sense.upgrade().unwrap();
        let error = RpcError::new(code::TERMINAL, "that text can't be sent here");
        *rec.refusal.lock().unwrap() = Some(error);
        let then = sense.clone();
        *rec.during.lock().unwrap() = Some(Box::new(move || {
            *then.upgrade().unwrap().refusal.lock().unwrap() = None;
        }));
    }));
    let long = format!("{} Which day?", "paste ".repeat(500));
    send(&d, &client, &in_group("long", "juno-ext", &long));
    let card = sent_to(&rec, GROUP).pop().unwrap();
    assert!(card.contains("Reply 1 to Approve"), "{card}");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    send(&d, &client, &in_group("newer", "alice-ext", "Which hall?"));
    let told = seen.lock().unwrap().last().unwrap().text.clone();
    assert!(
        told.contains("Which hall?") && told.contains("paste paste"),
        "{told}"
    );
    stop(d, client);
}

/// A newer message fails and is tried again while that card is open. None of its turns is told of
/// the held message, so none answers it, and it is still owed once the newer one is answered.
#[test]
fn a_newer_message_is_answered_without_the_one_a_card_holds() {
    let expires_at_ms = T15 + 5 * HOUR;
    let (runner, seen) = model(move |req| {
        let newer = req.text.contains("Which hall?");
        if req.clean_context && !newer {
            TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: "Run `book_room`".into(),
                min_trust: Trust::Friend,
                expires_at_ms,
            })
        } else if !req.clean_context && req.text.contains("[harness: owed]") {
            TurnReply::Text(if newer { "The east hall." } else { "Friday." }.into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    let long = format!("{} Which day?", "paste ".repeat(500));
    send(&d, &client, &in_group("long", "juno-ext", &long));
    let before = seen.lock().unwrap().len();
    send(&d, &client, &in_group("newer", "alice-ext", "Which hall?"));
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "The east hall.");
    let told = seen.lock().unwrap()[before..].to_vec();
    assert!(told.len() >= 3, "its own turn, the recovery and a retry");
    assert!(told.iter().all(|t| !t.text.contains("paste paste")));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    over(&d, 6 * HOUR);
    assert_eq!(sent_to(&rec, GROUP).last().unwrap(), "Friday.");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The host stops once a recovery's answer has landed, before it settles what the failed turn read.
/// That turn had saved its steps, so both messages had joined it.
#[test]
fn a_restart_after_a_recovery_answered_still_asks_about_a_cut_follow_up() {
    let (runner, seen) = model(|_| TurnReply::Text("Friday.".into()));
    let d = start(None, "v1", runner, T15);
    let store = &d.rig.store;
    let long = format!("{} Which day?", "paste ".repeat(500));
    let texts = [
        ("asked", "Is it on?"),
        ("short", "And where?"),
        ("long", &long),
    ];
    for (n, (id, text)) in (0..).zip(texts) {
        let key = format!("chat:chat-dm:{id}");
        let params = in_group(id, "juno-ext", text);
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        store.record_inbound(&event, T15 + n).unwrap();
        if id == "asked" {
            store.begin_turn(&key, 3, T15).unwrap();
            store.note_turn_error(&key, POISONED).unwrap();
        } else {
            store.join_turn("chat:chat-dm:asked", &key, T15).unwrap();
        }
    }
    let cut = ["chat:chat-dm:long".to_string()];
    store.note_cut("chat:chat-dm:asked", &cut, T15).unwrap();
    let answer = "out:chat:chat-dm:asked:1";
    let attempt = SideEffectAttempt {
        idempotency_key: answer,
        action: "sense.outbound",
        digest: "d",
        supports_idempotency: true,
        can_reconcile: false,
    };
    store.begin_side_effect(&attempt, T15).unwrap();
    store
        .record_receipt(answer, &json!({"message_id": "m1"}), T15)
        .unwrap();

    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let turns = seen.lock().unwrap().clone();
    assert_eq!(turns.len(), 1, "only the cut one is asked about");
    assert!(turns[0].text.contains("Which day?"));
    assert_eq!(sent_to(&rec, GROUP), ["Friday."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The turn read all of it and wrote before it failed. Its silent recovery saw only the start, so
/// whether that was the answer is for a turn that sees all of it to say.
#[test]
fn whether_a_long_message_has_its_answer_is_judged_by_a_turn_shown_all_of_it() {
    for retry_fails in [false, true] {
        let (runner, seen) = model(move |req| {
            let retries = req.text.contains("[harness: owed]") && !retry_fails;
            match req.clean_context || retries {
                true => TurnReply::Silent,
                false => refused_outright(),
            }
        });
        runner
            .wrote
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let d = start(None, "v1", runner, T15);
        let (client, _) = connected(&d);
        let text = format!("{} Which day?", "paste ".repeat(500));
        send(&d, &client, &in_group("answered", "juno-ext", &text));
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
        over(&d, HOUR);
        let tries = owed_turns(&seen);
        assert!(tries[0].contains("Which day?"));
        // A retry that fails too leaves a recovery that saw only the start.
        assert_eq!(owed(&d).len(), usize::from(retry_fails));
        stop(d, client);
    }
}

/// The chat's notes come before the message in a recovery's quote, so they can make a short one's
/// too long to show whole.
#[test]
fn silence_never_settles_a_question_whose_quote_the_chats_notes_made_too_long() {
    for (note, left) in [("note ".repeat(500), 1), ("[a note]".into(), 0)] {
        let (runner, seen) = model(|req| match req.clean_context {
            true => TurnReply::Silent,
            false => refused_outright(),
        });
        runner
            .wrote
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let d = start(None, "v1", runner, T15);
        let (key, store) = ("chat:chat-dm:asked", &d.rig.store);
        let params = in_group("asked", "juno-ext", "Which day?");
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, T15).unwrap();
        store.begin_turn(key, 1, T15).unwrap();
        store.fail_turn(key, "failed", 1).unwrap();
        let chat = format!("chat-dm:{GROUP}");
        store
            .leave_chat_note(&chat, None, "out:earlier:1", &note)
            .unwrap();
        let (client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        let turns = seen.lock().unwrap().clone();
        let recovery = turns.iter().find(|t| t.clean_context).unwrap();
        assert!(recovery.text.contains("Which day?"));
        assert_eq!(recovery.text.contains("the middle is left out"), left == 1);
        assert_eq!(owed(&d).len(), left);
        stop(d, client);
    }
}

#[test]
fn a_failed_retry_its_recovery_leaves_does_not_hold_back_an_older_long_message() {
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Silent
        } else if req.text.contains("Newer question?") {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        } else {
            TurnReply::Text("Here is the answer.".into())
        }
    });
    let d = start(None, "v1", runner, T15);
    for (n, question) in ["Older question?", "Newer question?"].iter().enumerate() {
        let key = format!("chat:chat-dm:held-{n}");
        let text = format!("{} {question}", "paste ".repeat(500));
        let params = in_group(&format!("held-{n}"), "juno-ext", &text);
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        d.rig.store.record_inbound(&event, T15 + n as u64).unwrap();
        d.rig.store.begin_turn(&key, 1, T15 + n as u64).unwrap();
        d.rig.store.fail_turn(&key, "failed", 1).unwrap();
    }
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    d.clock.advance(HOUR);
    d.rig.host.replay_owed("chat");
    assert!(d.rig.host.wait_idle(T));
    let turns = owed_turns(&seen);
    let of = |question: &str| turns.iter().filter(|t| t.contains(question)).count();
    assert_eq!((of("Newer question?"), of("Older question?")), (1, 1));
    assert_eq!(sent_to(&rec, GROUP), ["Here is the answer."]);
    stop(d, client);
}

#[test]
fn answering_the_newest_ten_does_not_settle_an_older_unshown_message() {
    let (runner, seen) = model(|_| TurnReply::Text("Here are the answers.".into()));
    let d = start(None, "v1", runner, T15);
    for n in 0..11 {
        let key = format!("chat:chat-dm:omitted-{n}");
        let params = in_group(
            &format!("omitted-{n}"),
            "juno-ext",
            &format!("Question {n}?"),
        );
        let payload = json!({"sense_id": "chat", "key": key, "params": params});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        d.rig.store.record_inbound(&event, T15 + n).unwrap();
        d.rig.store.begin_turn(&key, 1, T15 + n).unwrap();
        d.rig.store.fail_turn(&key, "failed", 1).unwrap();
    }
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let turns = owed_turns(&seen);
    assert_eq!(turns.len(), 1);
    assert!(turns[0].contains("1 older ones not shown"));
    assert!(!turns[0].contains("Question 0?"));
    for n in 1..11 {
        assert!(turns[0].contains(&format!("Question {n}?")));
    }
    let keys: Vec<_> = d
        .rig
        .store
        .owed_in_chat("chat-dm", GROUP, 0)
        .unwrap()
        .into_iter()
        .map(|m| m.inbound_key)
        .collect();
    assert_eq!(keys, ["chat:chat-dm:omitted-0"]);
    send(
        &d,
        &client,
        &in_group("later", "juno-ext", "One more question?"),
    );
    assert!(owed_turns(&seen).last().unwrap().contains("Question 0?"));
    assert!(
        owed(&d).is_empty(),
        "the later answer settles the shown question"
    );
    stop(d, client);
}

#[test]
fn a_stale_owed_message_is_left_to_the_agents_judgment() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Lunch today?"));
    let dir = stop(d, client);

    let (runner, seen) = model(|_| TurnReply::Silent);
    let d = start(Some(dir), "v2", runner, T15 + 30 * HOUR);
    let (client, rec) = connected(&d);
    wait_for("the owed turn ran", || owed_turns(&seen).len() == 1);
    assert!(d.rig.host.wait_idle(T));
    let brief = owed_turns(&seen).remove(0);
    assert!(
        brief.contains(
            "The newest of them arrived 30 h ago: decide whether a reply still makes sense. If \
             it doesn't, reply NO_REPLY."
        ),
        "{brief}"
    );
    assert!(sent_to(&rec, GROUP).is_empty(), "it chose to stay quiet");
    assert_eq!(owed(&d).len(), 1, "choosing silence is not an answer");
    send(&d, &client, &in_group("e2", "juno-ext", "Still there?"));
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .unwrap()
            .text
            .contains("Lunch today?")
    );
    assert_eq!(owed(&d).len(), 1, "a later silent turn still owes it");
    stop(d, client);
}

#[test]
fn a_failure_older_than_the_window_is_not_owed() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Old news"));
    let later = T15 + OWED_WINDOW_MS + HOUR;
    let store = &d.rig.store;
    for (key, at) in [("old", T15), ("new", later)] {
        store.join_turn("turn", key, at).unwrap();
        store.settle_owed(key, at).unwrap();
        store.mark_unanswered(key, at).unwrap();
    }
    store.set_flag("someone-elses", true, T15).unwrap();
    let dir = stop(d, client);

    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2", runner, later);
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert!(owed(&d).is_empty());
    assert!(owed_turns(&seen).is_empty());

    // What was recorded about answering messages that old is gone, and nothing else is.
    let store = &d.rig.store;
    for (key, kept) in [("old", false), ("new", true)] {
        assert_eq!(store.joined_turn(key).unwrap().is_some(), kept);
        assert_eq!(store.owed_settled(key).unwrap(), kept);
        assert_eq!(store.flag(&format!("unanswered:{key}")).unwrap(), kept);
    }
    assert!(store.flag("someone-elses").unwrap());
    stop(d, client);
}

#[test]
fn a_pause_holds_the_owed_turn_until_resume() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Still there?"));
    d.rig.store.set_flag("paused", true, T15).unwrap();
    let dir = stop(d, client);

    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen).is_empty(), "held while paused");

    d.rig.store.set_flag("paused", false, T15 + HOUR).unwrap();
    d.rig.host.notify_pause(false);
    wait_for("answered after resume", || sent_to(&rec, GROUP).len() == 1);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// A chat that owes an answer, held by a pause, on a host that retries sends at once and turns never.
fn held_by_a_pause() -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    held_by_a_pause_on(fixed_build())
}

fn held_by_a_pause_on(build: (Arc<FnRunner>, Seen)) -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    held_by_a_pause_shown(build, text_caps())
}

fn held_by_a_pause_shown(
    (next_build, seen): (Arc<FnRunner>, Seen),
    caps: Capabilities,
) -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Still there?"));
    d.rig.store.set_flag("paused", true, T15).unwrap();
    let dir = stop(d, client);

    let d = start_with(Some(dir), "v2", next_build, T15 + HOUR, |cfg| {
        cfg.outbound_retry_ms = vec![0, 0];
        cfg.max_turn_attempts = 1;
    });
    let (client, rec) = connect(&d.rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    assert!(d.rig.host.wait_idle(T));
    assert!(owed_turns(&seen).is_empty(), "held while paused");
    (d, client, rec, seen)
}

/// Sets `flag` while the next message is on its way, and has the sense refuse that message.
fn paused_during_the_next_send(d: &Daemon, rec: &Arc<Recorder>, flag: &str, error: RpcError) {
    let (store, sense, flag) = (d.rig.store.clone(), Arc::downgrade(rec), flag.to_string());
    *rec.during.lock().unwrap() = Some(Box::new(move || {
        store.set_flag(&flag, true, T15 + HOUR + 1).unwrap();
        *sense.upgrade().unwrap().refusal.lock().unwrap() = Some(error);
    }));
}

fn resume(d: &Daemon, rec: &Recorder, flag: &str) {
    *rec.refusal.lock().unwrap() = None;
    d.rig.store.set_flag(flag, false, T15 + HOUR + 2).unwrap();
    d.rig.host.notify_pause(false);
    d.rig.host.poll_outage_replays();
    assert!(d.rig.host.wait_idle(T));
}

#[test]
fn a_reply_held_by_a_second_pause_goes_out_once_at_the_next_resume() {
    // The last waited too long behind another message, so the sense never began it.
    for (flag, error) in [
        ("paused", RpcError::paused("sense is paused")),
        ("paused:chat", RpcError::paused("sense is paused")),
        ("paused", RpcError::too_late()),
    ] {
        let (d, client, rec, _) = held_by_a_pause();
        paused_during_the_next_send(&d, &rec, flag, error);
        resume(&d, &rec, "paused");
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "{flag}: tried once");
        assert_eq!(owed(&d).len(), 1, "{flag}: still owed");
        assert_eq!(d.rig.host.poll_outage_replays(), 0, "{flag}: held");

        rec.outbound.lock().unwrap().clear();
        resume(&d, &rec, flag);
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "{flag}: answered");
        assert!(owed(&d).is_empty());
        resume(&d, &rec, flag);
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "{flag}: answered once");
        stop(d, client);
    }
}

/// Its first words are in the chat already, so writing it again would show it twice.
#[test]
fn a_streamed_reply_whose_end_came_too_late_is_not_written_again() {
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let streams = FnRunner::new(move |req, on_delta| {
        kept.lock().unwrap().push(req.clone());
        on_delta("Sorry Juno, ");
        TurnReply::Text("Sorry Juno, I'm here.".into())
    });
    let caps = Capabilities {
        streaming_edits: true,
        ..text_caps()
    };
    let (d, client, rec, seen) = held_by_a_pause_shown((streams, seen), caps);
    paused_during_the_next_send(&d, &rec, "paused", RpcError::too_late());
    resume(&d, &rec, "paused");
    let ended = |o: &OutboundParams| o.kind == OutboundKind::StreamFinal;
    assert!(rec.outbound.lock().unwrap().iter().any(ended));
    resume(&d, &rec, "paused");
    assert_eq!(owed_turns(&seen).len(), 1, "written once");
    stop(d, client);
}

#[test]
fn a_question_sent_in_a_pause_is_answered_apart_from_an_owed_turn_still_running() {
    let (came, hears) = std::sync::mpsc::channel();
    let hears = std::sync::Mutex::new(hears);
    let (d, client, rec, seen) = held_by_a_pause_on(model(move |req| {
        if req.text.contains("Where do we meet?") {
            return TurnReply::Text("At the library.".into());
        }
        // Were the question to join this turn, it would be here soon after it came.
        if hears.lock().unwrap().recv_timeout(T).is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(300));
            req.cancel.take_steering();
        }
        TurnReply::Text("Yes, still here.".into())
    }));
    d.rig
        .store
        .set_flag("paused", false, T15 + HOUR + 1)
        .unwrap();
    d.rig.host.notify_pause(false);
    d.rig.host.poll_outage_replays();
    wait_for("the owed turn runs", || {
        let turns = d.rig.host.active_turns_snapshot();
        turns.iter().any(|t| t.steerable)
    });
    d.rig
        .store
        .set_flag("paused", true, T15 + HOUR + 2)
        .unwrap();
    *rec.holding.lock().unwrap() = true;
    client
        .send_inbound(&in_group("e2", "juno-ext", "Where do we meet?"))
        .unwrap();
    came.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP), ["At the library."]);
    assert_eq!(seen.lock().unwrap().len(), 2, "a turn of its own");
    stop(d, client);
}

#[test]
fn a_question_that_joined_an_owed_turn_is_answered_when_a_pause_holds_that_answer() {
    let (d, client, rec, seen) = held_by_a_pause_on(model(|req| {
        if req.text.contains("Where do we meet?") {
            return TurnReply::Text("At the library.".into());
        }
        let until = std::time::Instant::now() + T;
        while req.cancel.take_steering().is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        TurnReply::Text("Yes, and at the library.".into())
    }));
    let (store, sense) = (d.rig.store.clone(), Arc::downgrade(&rec));
    let joined = Arc::new(Mutex::new(false));
    let saw = joined.clone();
    *rec.during.lock().unwrap() = Some(Box::new(move || {
        *saw.lock().unwrap() = store.joined_turn("chat:chat-dm:e2").unwrap().is_some();
        store.set_flag("paused", true, T15 + HOUR + 2).unwrap();
        *sense.upgrade().unwrap().holding.lock().unwrap() = true;
    }));
    (d.rig.store)
        .set_flag("paused", false, T15 + HOUR + 1)
        .unwrap();
    d.rig.host.notify_pause(false);
    d.rig.host.poll_outage_replays();
    wait_for("the owed turn runs", || {
        let turns = d.rig.host.active_turns_snapshot();
        turns.iter().any(|t| t.steerable)
    });
    client
        .send_inbound(&in_group("e2", "juno-ext", "Where do we meet?"))
        .unwrap();
    wait_for("answered in the pause", || {
        sent_to(&rec, GROUP) == ["At the library."]
    });
    assert!(d.rig.host.wait_idle(T));
    assert!(*joined.lock().unwrap(), "it had joined the owed turn");
    let now = d.rig.store.joined_turn("chat:chat-dm:e2").unwrap();
    assert_eq!(now, None, "the owed turn's answer no longer counts as its");
    assert_eq!(seen.lock().unwrap().len(), 2, "a turn of its own");
    stop(d, client);
}

#[test]
fn a_question_whose_senders_check_was_cut_off_is_answered_in_a_pause_after_a_reconnect() {
    let (runner, _) = fixed_build();
    let now = ouro_core::exec::SystemClock.now_ms();
    let d = start(None, "v1", runner, now);
    let connect = || {
        let mut caps = text_caps();
        caps.actions = vec![ActionName::PersonVouch.as_str().into()];
        let (client, rec) = connect(&d.rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        *rec.action_result.lock().unwrap() = Some(json!({"known": true}));
        *rec.holding.lock().unwrap() = true;
        (client, rec)
    };
    d.rig.store.set_flag("paused", true, now).unwrap();
    let (client, rec) = connect();
    *rec.action_error.lock().unwrap() =
        Some(RpcError::new(code::RETRYABLE, "the sense disconnected"));
    send(&d, &client, &in_group("e1", "colleague-ext", "Thursday?"));
    assert!(sent_to(&rec, GROUP).is_empty());
    client.shutdown();

    let (client, rec) = connect();
    wait_for("answered", || sent_to(&rec, GROUP).len() == 1);
    assert!(d.rig.host.wait_idle(T));
    stop(d, client);
}

#[test]
fn a_reply_held_by_a_second_pause_outlives_a_restart_during_it() {
    // A restart soon after, and one so long after that the turn itself is too old to go on.
    for later in [1, 2 * HOUR] {
        let (d, client, rec, _) = held_by_a_pause();
        paused_during_the_next_send(&d, &rec, "paused", RpcError::paused("sense is paused"));
        resume(&d, &rec, "paused");
        let dir = stop(d, client);

        let (runner, seen) = fixed_build();
        let d = start(Some(dir), "v2", runner, T15 + HOUR + later);
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        assert!(owed_turns(&seen).is_empty(), "held after a restart");
        resume(&d, &rec, "paused");
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "answered {later} ms later");
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

#[test]
fn a_recovery_turns_reply_held_by_a_second_pause_goes_out_once_at_the_next_resume() {
    // A failure no retry fixes, and one that used up the turn's attempts.
    for retryable in [false, true] {
        let (d, client, rec, _) = held_by_a_pause_on(model(move |req| {
            if !req.clean_context {
                return TurnReply::Failed {
                    retryable,
                    outage: false,
                    detail: POISONED.into(),
                };
            }
            TurnReply::Text("Sorry, something broke on my side.".into())
        }));
        paused_during_the_next_send(&d, &rec, "paused", RpcError::paused("sense is paused"));
        resume(&d, &rec, "paused");
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "{retryable}: tried once");
        rec.outbound.lock().unwrap().clear();
        resume(&d, &rec, "paused");
        resume(&d, &rec, "paused");
        assert_eq!(
            sent_to(&rec, GROUP),
            ["Sorry, something broke on my side."],
            "{retryable}"
        );
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

#[test]
fn a_refusal_a_second_pause_held_is_kept_as_undelivered() {
    let (d, client, rec, seen) = held_by_a_pause_on(model(|_| TurnReply::Refused {
        reason: "declined".into(),
        already_sent: false,
    }));
    paused_during_the_next_send(&d, &rec, "paused", RpcError::paused("sense is paused"));
    resume(&d, &rec, "paused");
    let turn = seen.lock().unwrap()[1].inbound_key.clone().unwrap();
    let sent = d
        .rig
        .store
        .get_side_effect(&format!("out:{turn}:1"))
        .unwrap();
    assert!(sent.is_some_and(|sent| sent.receipt.is_none()));
    resume(&d, &rec, "paused");
    let turns = seen.lock().unwrap().len();
    assert_eq!(
        turns, 2,
        "the refused turn and the one that tells it are over"
    );
    stop(d, client);
}

/// The older message named the agent and its turn failed. What came after it was group talk.
#[test]
fn a_group_hears_of_a_refusal_when_an_owed_message_was_for_the_agent() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    let mut asked = in_group("e1", "juno-ext", "Still there?");
    asked.transport_meta["bot_mentioned"] = true.into();
    send(&d, &client, &asked);
    d.rig.store.set_flag("paused", true, T15).unwrap();
    send(&d, &client, &in_group("e2", "alice-ext", "Lunch?"));
    let dir = stop(d, client);

    let (runner, seen) = model(|req| match req.text.contains("Lunch?") {
        true => TurnReply::Refused {
            reason: "declined".into(),
            already_sent: false,
        },
        false => TurnReply::Text("told".into()),
    });
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    resume(&d, &rec, "paused");
    let turns: Vec<_> = (seen.lock().unwrap().iter())
        .map(|turn| turn.text.clone())
        .collect();
    assert!(turns[0].contains("Still there?"), "{turns:?}");
    assert_eq!(sent_to(&rec, GROUP), ["told"], "{turns:?}");
    stop(d, client);
}

#[test]
fn a_reply_that_more_than_a_pause_refused_is_not_sent_again() {
    for error in [
        RpcError::new(code::RETRYABLE, "the service is busy"),
        RpcError::new(code::UNCONFIRMED, "it may have arrived"),
    ] {
        let (d, client, rec, _) = held_by_a_pause();
        paused_during_the_next_send(&d, &rec, "paused", error.clone());
        resume(&d, &rec, "paused");
        rec.outbound.lock().unwrap().clear();
        resume(&d, &rec, "paused");
        assert!(sent_to(&rec, GROUP).is_empty(), "{error}");
        stop(d, client);
    }
}

/// The daemon froze while it wrote, and was paused before it woke.
#[test]
fn a_pause_during_the_write_before_an_owed_turn_holds_it_through_a_restart_until_resume() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Still there?"));
    d.rig.store.set_flag("paused", true, T15).unwrap();
    let dir = stop(d, client);

    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, _) = connected(&d);
    // The connect looks for owed messages by itself, and has to find the pause.
    assert!(d.rig.host.wait_idle(T));
    let store = &d.rig.store;
    store.set_flag("paused", false, T15 + HOUR).unwrap();
    paused_mid_write(&d.rig, T15 + HOUR + 1, || {
        assert_eq!(d.rig.host.replay_owed("chat"), 0);
    });
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(d.rig.host.poll_outage_replays(), 0);
    assert!(owed_turns(&seen).is_empty(), "held while paused");
    let dir = stop(d, client);

    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(d.rig.host.poll_outage_replays(), 0);
    assert!(owed_turns(&seen).is_empty(), "held after a restart");

    let store = &d.rig.store;
    store.set_flag("paused", false, T15 + HOUR + 2).unwrap();
    d.rig.host.notify_pause(false);
    assert_eq!(d.rig.host.poll_outage_replays(), 1);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP).len(), 1, "answered once");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn an_owed_turn_that_fails_again_gets_a_recovery_turn() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Are you ok?"));
    let dir = stop(d, client);

    // The new build still fails on the history, but its recovery turn answers.
    let (runner, seen) = model(|req| {
        if req.clean_context {
            TurnReply::Text("Yes, sorry, here now.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    wait_for("the recovery answered", || sent_to(&rec, GROUP).len() == 1);
    assert!(d.rig.host.wait_idle(T));
    let brief = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.clean_context)
        .unwrap()
        .text
        .clone();
    assert!(
        brief.contains("The message, as they wrote it:\n> Are you ok?"),
        "the owed message stands in for the replay's own: {brief}"
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn messages_a_failed_turn_took_in_stay_owed_with_it() {
    // The first turn waits for a second message to steer into it, takes it in, then fails.
    let (runner, seen) = model(|req| {
        if !req.session_id.contains(GROUP) {
            return TurnReply::Text("ok".into());
        }
        if !req.clean_context && req.text.contains("first") {
            let end = std::time::Instant::now() + T;
            while !req.cancel.has_steering() && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(req.cancel.take_steering().len(), 1);
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    client
        .send_inbound(&in_group("e1", "juno-ext", "first"))
        .unwrap();
    wait_for("the first turn runs", || {
        d.rig
            .host
            .active_turns_snapshot()
            .iter()
            .any(|t| t.steerable)
    });
    send(&d, &client, &in_group("e2", "juno-ext", "second"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)], "both stay owed");
    let keys: Vec<_> = d.rig.store.owed_inbound(0).unwrap()[0]
        .messages
        .iter()
        .map(|m| m.inbound_key.clone())
        .collect();
    let turns = seen.lock().unwrap().clone();
    let recovery = turns.iter().find(|req| req.clean_context).unwrap();
    assert_eq!(recovery.answers, keys);
    stop(d, client);
}

/// Whatever such a turn's own key is, an order is looked up by the message it was placed for.
#[test]
fn a_turn_that_answers_owed_messages_says_which() {
    let (runner, seen) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "first"));
    send(&d, &client, &in_group("e2", "juno-ext", "second"));
    let answers = |seen: &Seen| {
        let mut turns = Vec::new();
        for req in seen.lock().unwrap().iter() {
            let mut answers = req.answers.clone();
            answers[1..].sort();
            turns.push((req.clean_context, answers));
        }
        turns
    };
    let keys: Vec<_> = d.rig.store.owed_inbound(0).unwrap()[0]
        .messages
        .iter()
        .map(|m| m.inbound_key.clone())
        .collect();
    let (one, two) = (
        vec![keys[0].clone()],
        vec![keys[1].clone(), keys[0].clone()],
    );
    let told = [
        (false, one.clone()),
        (true, one),
        (false, two.clone()),
        (true, two.clone()),
    ];
    assert_eq!(answers(&seen), told);
    let dir = stop(d, client);

    let (runner, seen) = poisoned_build();
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, _) = connected(&d);
    wait_for("the owed turn", || seen.lock().unwrap().len() == 2);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(answers(&seen), [(false, two.clone()), (true, two)]);
    let turns = seen.lock().unwrap().clone();
    assert!(
        turns
            .iter()
            .all(|r| r.inbound_key.as_ref().unwrap().starts_with("owed:"))
    );
    stop(d, client);
}

#[test]
fn the_owner_is_oriented_about_a_chat_owed_for_more_than_ten_minutes() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "hello"));
    let chats = d.rig.store.owed_inbound(0).unwrap();

    assert_eq!(owed_orientation(&chats, T15 + 9 * 60_000), None, "not yet");
    let note = owed_orientation(&chats, T15 + 2 * HOUR).unwrap();
    assert_eq!(
        note,
        "owed answers (chats whose turns failed or whose replies may not have arrived; the host \
         keeps trying them, or you can answer them yourself):\n- \"Book \
         club\" (chat-dm): 1 unanswered message(s), the oldest 2 h ago; last error: turn failed: provider refused the request: [stored history item 41] \
         HTTP 400: messages.41.content.0: text content blocks must be non-empty"
    );
    stop(d, client);
}

/// The outage outlasts replays of the message too, each given up like the message itself.
#[test]
fn a_message_given_up_in_an_outage_is_answered_at_the_next_connect_on_the_same_build() {
    for outages in [0, 1, 2] {
        let down = Arc::new(Mutex::new(true));
        let d2 = down.clone();
        let (runner, seen) = model(move |req| {
            if *d2.lock().unwrap() {
                unreachable_model()
            } else if req.text.contains("[harness: owed]") {
                TurnReply::Text("Back now: yes.".into())
            } else {
                TurnReply::Text("ok".into())
            }
        });
        let d = start_with(None, "v1", runner, T15, |c| c.max_turn_attempts = 1);
        let (mut client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T), "nothing owed yet to replay");
        send(&d, &client, &in_group("e1", "juno-ext", "Coming tonight?"));
        for n in 1..=outages {
            client.shutdown();
            (client, _) = connected(&d);
            assert!(d.rig.host.wait_idle(T));
            assert_eq!(owed_turns(&seen).len(), n, "one try at each connect");
        }
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");

        *down.lock().unwrap() = false;
        client.shutdown();
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        assert_eq!(sent_to(&rec, GROUP), ["Back now: yes."], "{outages}");
        assert!(owed(&d).is_empty());

        client.shutdown();
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        assert!(sent_to(&rec, GROUP).is_empty(), "answered once");
        stop(d, client);
    }
}

/// A laptop asleep in the outage: the replay has tries left, but is too old to go on with.
#[test]
fn a_replay_its_sense_left_for_an_hour_in_an_outage_is_answered_when_it_returns() {
    let down = Arc::new(Mutex::new(true));
    let d2 = down.clone();
    let (runner, seen) = model(move |_| match *d2.lock().unwrap() {
        true => unreachable_model(),
        false => TurnReply::Text("Back now: yes.".into()),
    });
    let d = start_with(None, "v1", runner, T15, |c| c.max_turn_attempts = 2);
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T), "nothing owed yet to replay");
    send(&d, &client, &in_group("e1", "juno-ext", "Coming tonight?"));
    client.shutdown();
    d.clock.advance(HOUR);
    // Given up as too old, the message gets a replay of its own, which fails once.
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed_turns(&seen).len(), 1);
    client.shutdown();
    d.clock.advance(HOUR);

    *down.lock().unwrap() = false;
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP), ["Back now: yes."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_replay_too_old_to_go_on_with_is_tried_again_whether_it_failed_or_was_cut_off() {
    for failed in [None, Some("could not save the history")] {
        let down = Arc::new(Mutex::new(true));
        let d2 = down.clone();
        let (runner, _) = model(move |_| match *d2.lock().unwrap() {
            true => unreachable_model(),
            false => TurnReply::Text("Back now: yes.".into()),
        });
        let d = start_with(None, "v1", runner, T15, |c| c.max_turn_attempts = 2);
        let (client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T), "nothing owed yet to replay");
        send(&d, &client, &in_group("e1", "juno-ext", "Coming tonight?"));
        d.clock.advance(10 * 60 * 1000);
        assert_eq!(d.rig.host.poll_outage_replays(), 1);
        assert!(d.rig.host.wait_idle(T));
        client.shutdown();

        // The daemon stopped during the replay's first try, or just after it failed.
        let chats = d.rig.store.owed_inbound(T15 - HOUR).unwrap();
        let message = chats[0].newest().unwrap();
        let key = format!("owed:v1:{}", message.inbound_key);
        let mut payload = message.payload.clone();
        payload["key"] = json!(key);
        let replay = InboundEvent {
            transport: &chats[0].transport,
            idempotency_key: &key,
            payload: &payload,
        };
        let now = d.clock.now_ms();
        d.rig.store.record_inbound(&replay, now).unwrap();
        d.rig.store.begin_turn(&key, 2, now).unwrap();
        if let Some(why) = failed {
            d.rig.store.fail_turn(&key, why, 2).unwrap();
        }
        d.clock.advance(HOUR);

        *down.lock().unwrap() = false;
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        assert_eq!(sent_to(&rec, GROUP).len(), 1, "{failed:?}");
        stop(d, client);
    }
}

#[test]
fn a_replay_that_fails_for_good_after_an_outage_is_not_tried_again_at_once() {
    let down = Arc::new(Mutex::new(true));
    let d2 = down.clone();
    let (runner, seen) = model(move |_| {
        if *d2.lock().unwrap() {
            unreachable_model()
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start_with(None, "v1", runner, T15, |c| c.max_turn_attempts = 1);
    let (mut client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T), "nothing owed yet to replay");
    send(&d, &client, &in_group("e1", "juno-ext", "hello"));
    let mut calls = Vec::new();
    for still_down in [true, false, false, false] {
        *down.lock().unwrap() = still_down;
        client.shutdown();
        (client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        calls.push(seen.lock().unwrap().len());
    }
    assert!(calls[1] > calls[0], "tried once the outage was over");
    assert_eq!(calls[1..], [calls[1]; 3], "and not again");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "for the next try");
    stop(d, client);
}

#[test]
fn a_replay_that_crashes_after_an_outage_is_not_tried_again_at_once() {
    let down = Arc::new(Mutex::new(true));
    let d2 = down.clone();
    let (runner, seen) = model(move |_| {
        let down = *d2.lock().unwrap();
        assert!(down, "the turn crashes once the model is back");
        unreachable_model()
    });
    let d = start_with(None, "v1", runner, T15, |c| c.max_turn_attempts = 2);
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T), "nothing owed yet to replay");
    let next_try = || {
        d.clock.advance(10 * 60 * 1000);
        assert_eq!(d.rig.host.poll_outage_replays(), 1);
        assert!(d.rig.host.wait_idle(T));
    };
    send(&d, &client, &in_group("e1", "juno-ext", "hello"));
    next_try();
    client.shutdown();
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed_turns(&seen).len(), 1, "stopped by the outage");
    *down.lock().unwrap() = false;
    next_try();
    assert_eq!(owed_turns(&seen).len(), 2, "crashed");

    client.shutdown();
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed_turns(&seen).len(), 2, "left for the next try");
    stop(d, client);
}

/// A model that can't be asked until the test lets go of the other end of `ready`.
struct SlowToReady {
    runner: Arc<FnRunner>,
    waiting: mpsc::Sender<()>,
    ready: Mutex<mpsc::Receiver<()>>,
}

impl TurnRunner for SlowToReady {
    fn wait_ready(&self) -> bool {
        let _ = self.waiting.send(());
        let _ = self.ready.lock().unwrap().recv();
        true
    }
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        self.runner.run(req, on_delta)
    }
    fn resume(&self, session: &str, d: &ApprovalDecision, c: &CancelToken) -> TurnReply {
        self.runner.resume(session, d, c)
    }
}

#[test]
fn a_replay_whose_sense_left_before_it_started_is_answered_when_it_returns() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Still there?"));
    let dir = stop(d, client);

    let (waiting, waits) = mpsc::channel();
    let (hold, ready) = mpsc::channel();
    let runner = SlowToReady {
        runner: fixed_build().0,
        waiting,
        ready: Mutex::new(ready),
    };
    let d = start(Some(dir), "v2", Arc::new(runner), T15 + HOUR);
    let (client, _) = connected(&d);
    waits.recv_timeout(T).unwrap();
    client.shutdown();
    wait_for("the sense to be gone", || {
        d.rig.sink.names().iter().any(|n| n == "disconnected")
    });
    drop(hold);
    assert!(d.rig.host.wait_idle(T));

    d.clock.advance(HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_reconnect_right_after_a_turn_failed_does_not_retry_it() {
    let (runner, seen) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "hello"));
    let before = seen.lock().unwrap().len();
    client.shutdown();
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(seen.lock().unwrap().len(), before, "no new model call");
    assert_eq!(
        owed(&d),
        [(GROUP.to_string(), 1)],
        "still owed, for the next try"
    );
    stop(d, client);
}

#[test]
fn an_owed_turn_is_shown_what_the_agent_already_sent_the_chat_since() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(
        &d,
        &client,
        &in_group("e1", "juno-ext", "Are we on for Thursday?"),
    );
    // The agent answered by hand, outside any turn.
    d.clock.advance(HOUR);
    d.rig
        .host
        .send_proactive("chat", GROUP, "Yes, Thursday is on.", "hand-1")
        .unwrap();
    let dir = stop(d, client);

    let (runner, seen) = model(|_| TurnReply::Silent);
    let d = start(Some(dir), "v2", runner, T15 + 2 * HOUR);
    let (client, rec) = connected(&d);
    wait_for("the owed turn ran", || owed_turns(&seen).len() == 1);
    assert!(d.rig.host.wait_idle(T));
    let brief = owed_turns(&seen).remove(0);
    assert!(
        brief.contains(
            "Since the oldest of them, you sent this chat (newest first, 3 at most); if that already \
             answered them, reply NO_REPLY:\n- 60 min ago: Yes, Thursday is on."
        ),
        "{brief}"
    );
    assert!(sent_to(&rec, GROUP).is_empty());
    assert_eq!(
        owed(&d),
        vec![(GROUP.into(), 1)],
        "a proactive send alone does not confirm which question was answered"
    );
    stop(d, client);
}

/// A turn that starts afresh knows only its brief, so that says what a reply that may not have
/// arrived said: it may have said something was bought.
#[test]
fn a_recovery_turn_is_told_what_a_reply_that_may_not_have_arrived_said() {
    let failed = || TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: POISONED.into(),
    };
    let (runner, _) = model(|_| TurnReply::Text("Ordered the lamp, #1.".into()));
    let d = start_with(None, "v1", runner, T15, |c| {
        c.senses[0].idempotent_outbound = false;
    });
    let (client, rec) = connected(&d);
    *rec.refusal.lock().unwrap() = Some(RpcError::new(code::INTERNAL_ERROR, "closed"));
    send(&d, &client, &in_group("e1", "juno-ext", "A lamp, please"));
    let dir = stop(d, client);

    // The turn that wakes for it fails, so another one starts afresh.
    let (runner, seen) = model(move |req| {
        if req.clean_context {
            return TurnReply::Silent;
        }
        failed()
    });
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, _) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    let briefs: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.text.clone())
        .collect();
    assert!(!briefs.is_empty());
    for brief in briefs {
        let told = "> A lamp, please\n  Your reply was:\n  > Ordered the lamp, #1.\n";
        assert!(brief.contains(told), "{brief}");
    }
    stop(d, client);
}

/// The reply that was lost can be one to an owed message, and as long as replies get. What it bought
/// may be in its last words.
#[test]
fn a_recovery_turn_is_told_all_of_what_a_lost_reply_to_an_owed_message_said() {
    let once = |c: &mut HostConfig| c.senses[0].idempotent_outbound = false;
    let (runner, _) = poisoned_build();
    let d = start_with(None, "v1", runner, T15, once);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "A lamp, please"));
    let dir = stop(d, client);

    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let (runner, _) = model(move |_| {
        held.pass();
        TurnReply::Text(format!("{}Ordered the lamp, #1.", "Well. ".repeat(200)))
    });
    let d = start_with(Some(dir), "v2", runner, T15 + HOUR, once);
    let (client, rec) = connected(&d);
    gate.wait_reached(1);
    *rec.refusal.lock().unwrap() = Some(RpcError::new(code::INTERNAL_ERROR, "closed"));
    (0..9).for_each(|_| gate.release());
    assert!(d.rig.host.wait_idle(T));
    let dir = stop(d, client);

    let (runner, seen) = model(|req| {
        if req.clean_context {
            return TurnReply::Silent;
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start_with(Some(dir), "v3", runner, T15 + 2 * HOUR, once);
    let (client, _) = connected(&d);
    wait_for("both turns", || seen.lock().unwrap().len() == 2);
    assert!(d.rig.host.wait_idle(T));
    for req in seen.lock().unwrap().iter() {
        assert!(req.text.contains("Ordered the lamp, #1."), "{}", req.text);
    }
    stop(d, client);
}

/// An order placed for messages of several people isn't one person's.
#[test]
fn a_turn_says_who_wrote_the_messages_it_answers_when_that_is_several_people() {
    for (second, others) in [
        ("juno-ext", &[][..]),
        ("alice-ext", &["alice-ext", "juno-ext"][..]),
    ] {
        let (runner, seen) = poisoned_build();
        let d = start(None, "v1", runner, T15);
        let (client, _) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "first"));
        send(&d, &client, &in_group("e2", second, "second"));
        let turns = seen.lock().unwrap();
        let said: Vec<_> = turns.iter().map(|req| req.askers.clone()).collect();
        assert_eq!(said, [&[][..], &[], others, others], "{second}");
        drop(turns);
        stop(d, client);
    }
}

/// The agent is asked once whether to repeat a reply that may not have arrived. Resting means it
/// judged the reply did, so no later build asks again.
#[test]
fn resting_on_a_reply_that_may_have_arrived_settles_it_for_every_build() {
    let (runner, _) = fixed_build();
    let d = start_with(None, "v1", runner, T15, |c| {
        c.senses[0].idempotent_outbound = false;
    });
    let (client, rec) = connected(&d);
    *rec.refusal.lock().unwrap() = Some(RpcError::new(code::INTERNAL_ERROR, "closed"));
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    let mut dir = stop(d, client);

    for (build, woken) in [("v1", 1), ("v2", 0)] {
        let (runner, seen) = model(|_| TurnReply::Silent);
        let d = start(Some(dir), build, runner, T15 + HOUR);
        let (client, rec) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        assert_eq!(owed_turns(&seen).len(), woken, "on {build}");
        assert!(sent_to(&rec, GROUP).is_empty());
        assert!(owed(&d).is_empty(), "on {build}");
        dir = stop(d, client);
    }
}

/// Moves the clock on by `ms` and has the host look for what is due, as its own thread does.
fn later(d: &Daemon, ms: u64) -> usize {
    d.clock.advance(ms);
    let queued = d.rig.host.poll_outage_replays();
    assert!(d.rig.host.wait_idle(T));
    queued
}

/// Every step the host takes on its own over `ms`, a minute at a time.
fn over(d: &Daemon, ms: u64) -> usize {
    (0..ms / MINUTE).map(|_| later(d, MINUTE)).sum()
}

const MINUTE: u64 = 60_000;

/// What stops a turn on an overloaded machine: it is given up as dead, and may be tried again.
fn stood_still() -> TurnReply {
    TurnReply::Failed {
        retryable: true,
        outage: false,
        detail: "the turn stood still for 180 seconds".into(),
    }
}

/// A model that is stuck until `well` is set, and what it was asked.
fn stuck_until(well: &Arc<Mutex<bool>>, answer: &'static str) -> (Arc<FnRunner>, Seen) {
    let well = well.clone();
    model(move |req| {
        if !req.session_id.contains(GROUP) {
            TurnReply::Text("ok".into())
        } else if *well.lock().unwrap() {
            TurnReply::Text(answer.into())
        } else {
            stood_still()
        }
    })
}

/// Three tries and a recovery turn all fail on a slow machine. Nobody writes again, nothing
/// reconnects and no new build comes, and the message is answered once the machine is well.
#[test]
fn a_message_given_up_is_answered_with_no_new_message_reconnect_or_build() {
    let well = Arc::new(Mutex::new(false));
    let (runner, _) = stuck_until(&well, "Yes, Thursday works.");
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 10 * MINUTE);
    assert!(sent_to(&rec, GROUP).is_empty());
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");

    *well.lock().unwrap() = true;
    over(&d, 10 * MINUTE);
    assert_eq!(sent_to(&rec, GROUP), ["Yes, Thursday works."]);
    assert!(owed(&d).is_empty());
    assert_eq!(over(&d, 3 * HOUR), 0, "answered once");
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    stop(d, client);
}

/// The tries go on for as long as it takes, thin out, and are told of once.
#[test]
fn tries_thin_out_and_the_owner_hears_of_the_failure_once() {
    let well = Arc::new(Mutex::new(false));
    let (runner, _) = stuck_until(&well, "Here at last.");
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    let hello = inbound("chat-dm", OWNER_CHAT, "alice-ext", "o1", "hi");
    send(&d, &client, &hello);
    send(&d, &client, &in_group("e1", "juno-ext", "Are you ok?"));

    let first_hour = over(&d, HOUR);
    assert!((5..=20).contains(&first_hour), "{first_hour} in an hour");
    let next_five = over(&d, 5 * HOUR);
    assert!((5..=10).contains(&next_five), "{next_five} in five hours");
    let next_day = over(&d, 24 * HOUR);
    assert!((22..=25).contains(&next_day), "{next_day} in a day");
    let told = sent_to(&rec, OWNER_CHAT);
    assert_eq!(told.len(), 2, "its answer, and one word about it: {told:?}");
    assert_eq!(told[1], "ok", "the agent told them itself");
    assert!(sent_to(&rec, GROUP).is_empty());

    *well.lock().unwrap() = true;
    over(&d, 2 * HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Here at last."]);
    stop(d, client);
}

/// A restart on the same build keeps the message and when it was last tried.
#[test]
fn a_restart_neither_forgets_a_given_up_message_nor_tries_it_at_once() {
    let well = Arc::new(Mutex::new(false));
    let (runner, _) = stuck_until(&well, "unused");
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 40 * MINUTE);
    let mut now = d.clock.now_ms();
    let mut dir = stop(d, client);
    for _ in 0..3 {
        let (runner, seen) = stuck_until(&well, "unused");
        let d = start(Some(dir), "v1", runner, now);
        let (client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        let calls = seen.lock().unwrap().len();
        assert!(
            calls <= 2,
            "a restart is no reason for more than a due try: {calls}"
        );
        now = d.clock.now_ms();
        dir = stop(d, client);
    }

    *well.lock().unwrap() = true;
    let (runner, _) = stuck_until(&well, "Yes, Thursday works.");
    let d = start(Some(dir), "v1", runner, now);
    let (client, rec) = connected(&d);
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Yes, Thursday works."]);
    stop(d, client);
}

#[test]
fn an_agent_that_leaves_a_given_up_message_is_not_asked_again() {
    for recovering in [true, false] {
        let failing = Arc::new(Mutex::new(true));
        let f2 = failing.clone();
        let (runner, seen) = model(move |req| {
            if *f2.lock().unwrap() && !(recovering && req.clean_context) {
                stood_still()
            } else {
                TurnReply::Silent
            }
        });
        let d = start(None, "v1", runner, T15);
        let (client, rec) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "ok, night!"));
        over(&d, 5 * MINUTE);
        *failing.lock().unwrap() = false;
        over(&d, HOUR);
        let calls = seen.lock().unwrap().len();
        let asked = owed_turns(&seen).len();
        assert_eq!(asked > 0, !recovering, "asked in {asked} tries");
        assert_eq!(over(&d, 24 * HOUR), 0, "recovering: {recovering}");
        assert_eq!(seen.lock().unwrap().len(), calls);
        assert!(sent_to(&rec, GROUP).is_empty());
        stop(d, client);
    }
}

/// A message that crashes every turn that reads it is tried no faster, and one written after it is
/// answered at once.
#[test]
fn a_message_that_always_crashes_its_turn_neither_loops_nor_holds_up_the_next() {
    let (runner, seen) = model(|req| {
        assert!(!req.text.contains("BOOM") || req.text.contains("Dinner?"));
        TurnReply::Text("Seven.".into())
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "BOOM"));
    over(&d, HOUR);
    let crashes = seen.lock().unwrap().len();
    assert!((5..=20).contains(&crashes), "{crashes} in an hour");

    send(&d, &client, &in_group("e2", "juno-ext", "Dinner?"));
    assert_eq!(sent_to(&rec, GROUP), ["Seven."]);
    assert_eq!(over(&d, 3 * HOUR), 0, "that turn was shown both");
    stop(d, client);
}

/// The model stays out past every try. No reconnect comes, and the message is answered.
#[test]
fn a_message_given_up_in_an_outage_is_answered_while_its_sense_stays_connected() {
    let down = Arc::new(Mutex::new(true));
    let d2 = down.clone();
    let (runner, _) = model(move |_| match *d2.lock().unwrap() {
        true => unreachable_model(),
        false => TurnReply::Text("Back now: yes.".into()),
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Coming tonight?"));
    over(&d, HOUR);
    assert!(sent_to(&rec, GROUP).is_empty());
    *down.lock().unwrap() = false;
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Back now: yes."]);
    assert_eq!(over(&d, 3 * HOUR), 0, "answered once");
    stop(d, client);
}

/// What the agent sent the chat meanwhile, from another session, is shown to the
/// next try, which can leave it there.
#[test]
fn a_try_after_the_agent_wrote_there_is_shown_what_it_said() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, seen) = model(move |_| match *w2.lock().unwrap() {
        true => TurnReply::Silent,
        false => stood_still(),
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 5 * MINUTE);
    d.rig
        .host
        .send_proactive("chat", GROUP, "Thursday works.", "p1")
        .unwrap();
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    let turns = owed_turns(&seen);
    let last = turns.last().unwrap();
    assert!(last.contains("Trying before didn't work"), "{last}");
    assert!(last.contains("Thursday works."), "{last}");
    assert_eq!(over(&d, 3 * HOUR), 0, "left there");
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works."]);
    stop(d, client);
}

/// Juno asks, the turn sends `sent` with `send_message`, and every try fails with `failed` until
/// `well`. Then the model says `then`, and complains if it isn't shown what that turn sent.
fn wrote_then_failed(
    well: &Arc<Mutex<bool>>,
    sent: &str,
    failed: fn() -> TurnReply,
    then: TurnReply,
) -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    let w2 = well.clone();
    let shown = format!("before it failed: \"{sent}\"");
    let (runner, seen) = model(move |req| match *w2.lock().unwrap() {
        true if !req.text.contains(&shown) => TurnReply::Text("What did I say?".into()),
        true => then.clone(),
        false => failed(),
    });
    let wrote = runner.clone();
    wrote.words.lock().unwrap().text = sent.into();
    *wrote.wrote_as.lock().unwrap() = Some("chat:chat-dm:e1".into());
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    wrote.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    d.rig
        .host
        .send_proactive("chat", GROUP, sent, "p1")
        .unwrap();
    (d, client, rec, seen)
}

fn refused_outright() -> TurnReply {
    TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: POISONED.into(),
    }
}

/// "On it" is no answer, however the turn that said it ends and with or without a turn that
/// recovers it. The next try is shown it and gives the answer, once.
#[test]
fn a_note_before_a_failure_leaves_the_answer_owed() {
    for failed in [unreachable_model, stood_still, refused_outright] {
        let well = Arc::new(Mutex::new(false));
        let answer = TurnReply::Text("Yes, Thursday works.".into());
        let (d, client, rec, seen) = wrote_then_failed(&well, "On it, one moment.", failed, answer);
        over(&d, 2 * HOUR);
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
        assert_eq!(sent_to(&rec, GROUP), ["On it, one moment."]);
        *well.lock().unwrap() = true;
        over(&d, 2 * HOUR);
        let sent = sent_to(&rec, GROUP);
        assert_eq!(sent, ["On it, one moment.", "Yes, Thursday works."]);
        let tries = owed_turns(&seen);
        let last = tries.last().unwrap();
        assert!(last.contains("On it, one moment."), "{last}");
        assert!(last.contains("A promise isn't an answer"), "{last}");
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

/// What it sent was the whole answer. The try that is shown it, whatever else went to the chat
/// since, leaves it there, and no later build asks again.
#[test]
fn an_answer_before_a_failure_is_not_said_again() {
    let well = Arc::new(Mutex::new(false));
    let (d, client, rec, seen) = wrote_then_failed(
        &well,
        "Yes, Thursday works.",
        refused_outright,
        TurnReply::Silent,
    );
    let later = ["Bins go out.", "Rain at six.", "Milk is low."];
    for words in later {
        let sent = d.rig.host.send_proactive("chat", GROUP, words, words);
        sent.unwrap();
    }
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    assert_eq!(owed_turns(&seen).len(), 1);
    assert!(owed(&d).is_empty(), "it judged they have their answer");
    assert_eq!(over(&d, 3 * HOUR), 0);
    let sent = sent_to(&rec, GROUP);
    assert_eq!(sent[0], "Yes, Thursday works.");
    assert_eq!(sent[1..], later);
    let dir = stop(d, client);
    let (runner, seen) = fixed_build();
    let d = start(Some(dir), "v2", runner, T15 + 5 * HOUR);
    let (client, rec) = connected(&d);
    over(&d, HOUR);
    assert!(owed_turns(&seen).is_empty());
    assert!(sent_to(&rec, GROUP).is_empty());
    stop(d, client);
}

/// What it sent may not have arrived, so the agent's silence about it settles nothing.
#[test]
fn an_answer_that_may_not_have_arrived_stays_owed() {
    let well = Arc::new(Mutex::new(false));
    let words = "Yes, Thursday works.";
    let (runner, seen) = model({
        let well = well.clone();
        move |_| match *well.lock().unwrap() {
            true => TurnReply::Silent,
            false => refused_outright(),
        }
    });
    *runner.words.lock().unwrap() = Wrote {
        by: String::new(),
        text: words.into(),
        confirmed: false,
    };
    runner
        .wrote
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    let tries = owed_turns(&seen);
    let shown = format!("\"{words}\" (it may not have arrived");
    assert!(tries.last().unwrap().contains(&shown), "{tries:?}");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    stop(d, client);
}

/// The oldest of eleven owed messages, the one the agent said "on it" about, doesn't fit in the
/// brief. Silence about the ten that do says nothing of it, so it gets a try of its own.
#[test]
fn silence_never_settles_a_message_the_brief_left_out() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, seen) = model(move |_| match *w2.lock().unwrap() {
        true => TurnReply::Silent,
        false => refused_outright(),
    });
    let wrote = runner.clone();
    *wrote.wrote_as.lock().unwrap() = Some("chat:chat-dm:e1".into());
    wrote.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    for n in 1..=11 {
        let words = format!("Question {n}?");
        send(&d, &client, &in_group(&format!("e{n}"), "juno-ext", &words));
    }
    *well.lock().unwrap() = true;
    let before = owed_turns(&seen).len();
    over(&d, 2 * HOUR);
    let tries = &owed_turns(&seen)[before..];
    assert_eq!(tries.len(), 2, "{tries:?}");
    assert!(tries[0].contains("1 older ones not shown"), "{tries:?}");
    assert!(!tries[0].contains("> Question 1?"), "{tries:?}");
    assert!(tries[1].contains("> Question 1?"), "{tries:?}");
    assert_eq!(owed(&d), [(GROUP.to_string(), 10)]);
    stop(d, client);
}

/// An answer to the ten that fit says nothing of the one that didn't, so that one is answered next.
#[test]
fn an_answer_never_settles_a_message_the_brief_left_out() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, seen) = model(move |req| match *w2.lock().unwrap() {
        true if req.text.contains("> Question 1?") => {
            TurnReply::Text("And yes to the first.".into())
        }
        true => TurnReply::Text("Yes to all ten.".into()),
        false => refused_outright(),
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    for n in 1..=11 {
        let words = format!("Question {n}?");
        send(&d, &client, &in_group(&format!("e{n}"), "juno-ext", &words));
    }
    *well.lock().unwrap() = true;
    let before = owed_turns(&seen).len();
    over(&d, 2 * HOUR);
    let tries = &owed_turns(&seen)[before..];
    assert_eq!(tries.len(), 2, "{tries:?}");
    assert!(tries[0].contains("1 older ones not shown"), "{tries:?}");
    assert_eq!(
        sent_to(&rec, GROUP),
        ["Yes to all ten.", "And yes to the first."]
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The same when the oldest was answered and that answer may not have arrived: it is asked about at
/// the next connect.
#[test]
fn silence_never_settles_a_lost_reply_the_brief_left_out() {
    silence_leaves_the_oldest(false);
}

/// Nor when none of the eleven answers is known to have arrived.
#[test]
fn silence_never_settles_the_oldest_of_many_lost_replies() {
    silence_leaves_the_oldest(true);
}

fn silence_leaves_the_oldest(all_answered: bool) {
    let (runner, _) = model(move |req| match req.text.contains("Question 1?") {
        true if !req.text.contains("Question 2?") => TurnReply::Text("Yes.".into()),
        _ if all_answered => TurnReply::Text("Yes.".into()),
        _ => refused_outright(),
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.senses[0].idempotent_outbound = false;
    });
    let (client, rec) = connected(&d);
    *rec.refusal.lock().unwrap() = Some(RpcError::new(code::INTERNAL_ERROR, "closed"));
    for n in 1..=11 {
        let words = format!("Question {n}?");
        send(&d, &client, &in_group(&format!("e{n}"), "juno-ext", &words));
    }
    let mut dir = stop(d, client);

    for (asked, left) in [(false, 11), (true, 10)] {
        let (runner, seen) = model(|_| TurnReply::Silent);
        let d = start(Some(dir), "v2", runner, T15 + HOUR);
        let (client, _) = connected(&d);
        assert!(d.rig.host.wait_idle(T));
        let tries = owed_turns(&seen);
        assert_eq!(tries.len(), 1, "{tries:?}");
        assert_eq!(tries[0].contains("> Question 1?"), asked, "{tries:?}");
        assert_eq!(owed(&d), [(GROUP.to_string(), left)]);
        dir = stop(d, client);
    }
}

/// The recovery turn is told of the note and that it is no answer, and its silence settles the
/// message, unless the note may not have arrived. So does its answer.
#[test]
fn a_recovery_turn_judges_what_was_sent_before_the_failure() {
    let whole = "Yes, Thursday works.";
    for (words, then, confirmed, sent) in [
        (whole, TurnReply::Silent, true, 0),
        (whole, TurnReply::Silent, false, 0),
        ("Let me look.", TurnReply::Text(whole.into()), true, 1),
    ] {
        let (runner, seen) = model(move |req| match req.clean_context {
            true => then.clone(),
            false => refused_outright(),
        });
        *runner.words.lock().unwrap() = Wrote {
            by: String::new(),
            text: words.into(),
            confirmed,
        };
        runner
            .wrote
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let d = start(None, "v1", runner, T15);
        let (client, rec) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        let seen = seen.lock().unwrap().clone();
        let brief = &seen.iter().find(|r| r.clean_context).unwrap().text;
        assert!(brief.contains("A promise isn't an answer"), "{brief}");
        assert!(brief.contains(&format!("- \"{words}\"")), "{brief}");
        assert!(!brief.contains("nothing was sent"), "{brief}");
        assert_eq!(sent_to(&rec, GROUP).len(), sent);
        assert_eq!(owed(&d).is_empty(), confirmed);
        assert_eq!(over(&d, 3 * HOUR), 0, "not asked again");
        stop(d, client);
    }
}

/// The first message's turn said nothing. Silence about the second, which had "on it", says
/// nothing of the first, so neither is taken as answered.
#[test]
fn silence_about_one_message_never_settles_an_older_one() {
    let (runner, _) = model(
        move |req| match req.clean_context && req.text.contains("Friday") {
            true => TurnReply::Silent,
            false => refused_outright(),
        },
    );
    *runner.wrote_as.lock().unwrap() = Some("chat:chat-dm:e2".into());
    runner
        .wrote
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);
    stop(d, client);
}

/// A new message comes before the next try. Its turn is shown what was sent about the owed one.
#[test]
fn a_new_message_is_told_what_was_sent_about_an_owed_one() {
    let well = Arc::new(Mutex::new(false));
    let both = TurnReply::Text("Yes to both.".into());
    let (d, client, _, seen) =
        wrote_then_failed(&well, "On it, one moment.", refused_outright, both);
    *well.lock().unwrap() = true;
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    let told = seen.lock().unwrap().last().unwrap().text.clone();
    assert!(told.contains("Friday"), "{told}");
    assert!(told.contains("On it, one moment."), "{told}");
    assert!(told.contains("A promise isn't an answer"), "{told}");
    stop(d, client);
}

/// The daemon restarts during a pause, and the pause ends without the host being told.
#[test]
fn a_given_up_message_is_tried_after_a_pause_however_the_pause_ends() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    d.rig.store.set_flag("paused", true, T15 + 1).unwrap();
    let dir = stop(d, client);

    let (runner, _) = fixed_build();
    let d = start(Some(dir), "v1", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    assert_eq!(over(&d, HOUR), 0, "paused");
    let now = d.clock.now_ms();
    d.rig.store.set_flag("paused", false, now).unwrap();
    over(&d, 5 * MINUTE);
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    stop(d, client);
}

/// A try that something left unfinished, with nothing to go on with it, is taken up again.
#[test]
fn a_try_left_unfinished_while_the_sense_stays_connected_is_taken_up_again() {
    let well = Arc::new(Mutex::new(false));
    let (runner, _) = stuck_until(&well, "Yes, Thursday works.");
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 10 * MINUTE);
    let chats = d.rig.store.owed_inbound(0).unwrap();
    let key = format!("owed:v1:{}", chats[0].newest().unwrap().inbound_key);
    let store = &d.rig.store;
    store
        .reopen_failed(&key, 3, d.clock.now_ms())
        .unwrap()
        .unwrap();
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Yes, Thursday works."]);
    stop(d, client);
}

/// Starts that didn't count against a turn say nothing about the later turn that answers its message.
#[test]
fn a_new_try_at_a_message_starts_with_its_own_count() {
    let (runner, _) = stuck_until(&Arc::default(), "never");
    let d = start(None, "v1", runner, T15);
    let (client, _rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    let store = &d.rig.store;
    let first = "chat:chat-dm:e1";
    assert_eq!(store.turn_attempt(first).unwrap().unwrap().attempts, 1);
    store.note_turn_step(first, "v2-0.0.1").unwrap();
    let key = format!("owed:v1:{first}");
    let tried = (0..HOUR / MINUTE)
        .find_map(|_| {
            later(&d, MINUTE);
            store.turn_attempt(&key).unwrap()
        })
        .expect("tried again");
    assert!(tried.attempts > 0);
    assert_eq!(tried.fruitless, tried.attempts);
    stop(d, client);
}

/// A try waits out an outage while a second message fails for good. Each gets its own answer, once.
#[test]
fn a_waiting_try_answers_its_own_message_and_not_one_that_failed_since() {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    let dir = stop(d, client);
    // A new build tries at once and meets an outage, so its try waits for the next.
    let phase = Arc::new(Mutex::new("out"));
    let p2 = phase.clone();
    let (runner, seen) = model(move |req| match *p2.lock().unwrap() {
        "out" => unreachable_model(),
        "well" => TurnReply::Text(match req.text.contains("Friday") {
            true => "Friday too.".into(),
            false => "Thursday works.".into(),
        }),
        _ => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        },
    });
    let d = start(Some(dir), "v2", runner, T15 + HOUR);
    let (client, rec) = connected(&d);
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed_turns(&seen).len(), 1);
    *phase.lock().unwrap() = "poisoned";
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    *phase.lock().unwrap() = "well";
    assert_eq!(later(&d, 20_000), 1, "the first message's try is due first");
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works."]);
    assert_eq!(
        owed(&d),
        [(GROUP.to_string(), 1)],
        "the second is still owed"
    );
    over(&d, 3 * HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works.", "Friday too."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The first message is answered while a later one still waits for its next try. When that one is
/// given up too, it is still owed.
#[test]
fn an_answer_leaves_a_later_message_that_was_still_being_tried() {
    let phase = Arc::new(Mutex::new("stuck"));
    let p2 = phase.clone();
    let (runner, _) = model(move |req| match *p2.lock().unwrap() {
        "well" => TurnReply::Text("Friday too.".into()),
        // The second message's own turn meets an outage; the first one's try gets through.
        "mixed" if req.text.starts_with("[harness: owed] These") => {
            TurnReply::Text("Thursday works.".into())
        }
        "mixed" | "out" => unreachable_model(),
        _ => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        },
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outage_replay.backoff_ms = vec![5 * MINUTE];
    });
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *phase.lock().unwrap() = "out";
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    *phase.lock().unwrap() = "mixed";
    assert_eq!(later(&d, MINUTE), 1, "the first message's try");
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works."]);
    *phase.lock().unwrap() = "out";
    over(&d, 20 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");
    *phase.lock().unwrap() = "well";
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works.", "Friday too."]);
    stop(d, client);
}

/// A later message is answered while an earlier one still waits for its next try. The answer was
/// given without it, so when it is given up it is still owed.
#[test]
fn an_answer_leaves_an_earlier_message_that_was_still_being_tried() {
    let phase = Arc::new(Mutex::new("out"));
    let p2 = phase.clone();
    let (runner, _) = model(move |req| match *p2.lock().unwrap() {
        "well" if req.text.contains("Thursday?") => TurnReply::Text("Thursday works.".into()),
        "well" => TurnReply::Text("Friday too.".into()),
        _ => unreachable_model(),
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outage_replay.backoff_ms = vec![5 * MINUTE];
    });
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *phase.lock().unwrap() = "well";
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    assert_eq!(sent_to(&rec, GROUP), ["Friday too."]);
    *phase.lock().unwrap() = "out";
    over(&d, 20 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");
    *phase.lock().unwrap() = "well";
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Friday too.", "Thursday works."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The turn that answers the first message reads the third as it runs, while the second waits for
/// its next try. Its answer covers those two and not the second.
#[test]
fn an_answer_leaves_a_waiting_message_between_two_it_read() {
    let phase = Arc::new(Mutex::new("stuck"));
    let p2 = phase.clone();
    let (runner, seen) = model(move |req| match *p2.lock().unwrap() {
        "well" => TurnReply::Text("Friday too.".into()),
        "mixed" if req.text.starts_with("[harness: owed] These") => {
            let end = std::time::Instant::now() + T;
            while !req.cancel.has_steering() && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(req.cancel.take_steering().len(), 1);
            TurnReply::Text("Thursday works, and Saturday.".into())
        }
        "mixed" | "out" => unreachable_model(),
        _ => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        },
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outage_replay.backoff_ms = vec![5 * MINUTE];
    });
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *phase.lock().unwrap() = "out";
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    *phase.lock().unwrap() = "mixed";
    let before = seen.lock().unwrap().len();
    d.clock.advance(MINUTE);
    assert_eq!(d.rig.host.poll_outage_replays(), 1, "the first's try");
    wait_for("the first message's try runs", || {
        seen.lock().unwrap().len() > before
    });
    send(&d, &client, &in_group("e3", "juno-ext", "Saturday?"));
    assert_eq!(sent_to(&rec, GROUP), ["Thursday works, and Saturday."]);
    *phase.lock().unwrap() = "out";
    over(&d, 20 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "the second is owed");
    *phase.lock().unwrap() = "well";
    over(&d, HOUR);
    assert_eq!(
        sent_to(&rec, GROUP),
        ["Thursday works, and Saturday.", "Friday too."]
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// Two messages wait for their next tries and the first is given up. The second's next try answers
/// it too if it is shown it, and not if it goes on from the steps it saved before.
#[test]
fn a_retried_turn_answers_what_was_given_up_since_only_if_shown_it() {
    for goes_on in [false, true] {
        let well = Arc::new(Mutex::new(false));
        let w2 = well.clone();
        // Only the second's own turn gets through, not the try at the first that is due as well.
        let (runner, _) = model(move |req| {
            if *w2.lock().unwrap() && !req.text.starts_with("[harness: owed] These") {
                TurnReply::Text("Both work.".into())
            } else {
                unreachable_model()
            }
        });
        runner
            .goes_on
            .store(goes_on, std::sync::atomic::Ordering::SeqCst);
        let d = start_with(None, "v1", runner, T15, |c| {
            c.outage_replay.backoff_ms = vec![5 * MINUTE];
        });
        let (client, rec) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        later(&d, 4 * MINUTE);
        send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
        let gave_up = (0..30).any(|_| {
            later(&d, MINUTE);
            !owed(&d).is_empty()
        });
        assert!(gave_up, "the first is given up");
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "and not yet the second");
        *well.lock().unwrap() = true;
        while sent_to(&rec, GROUP).is_empty() {
            later(&d, MINUTE);
        }
        let left = if goes_on {
            vec![(GROUP.to_string(), 1)]
        } else {
            Vec::new()
        };
        assert_eq!(owed(&d), left, "goes on from saved steps: {goes_on}");
        stop(d, client);
    }
}

/// A message is given up, and then somebody resumes check-ins while the model is away. The host says
/// so in a fixed line, which answers nothing they asked before.
#[test]
fn what_the_host_says_itself_answers_no_earlier_message() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, _) = model(move |_| {
        if *w2.lock().unwrap() {
            TurnReply::Text("Thursday works.".into())
        } else {
            unreachable_model()
        }
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outage_replay.backoff_ms = vec![5 * MINUTE];
    });
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 20 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up");
    send(&d, &client, &in_group("e2", "juno-ext", "/resume"));
    assert_eq!(sent_to(&rec, GROUP).len(), 1, "the host says it resumed");
    assert_eq!(
        owed(&d),
        [(GROUP.to_string(), 1)],
        "and still owes the first"
    );
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP)[1..], ["Thursday works."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// The turn that has to tell somebody they resumed the agent isn't shown the older message, so neither
/// its words nor the fixed line that goes out when it says nothing answers more than the `/resume`.
#[test]
fn a_turn_that_only_tells_answers_no_earlier_message() {
    for (said, sent) in [(Some("I'm back"), "I'm back"), (None, "Resumed")] {
        let (runner, seen) = model(move |req| {
            if req.text.contains("Tell them") {
                said.map_or(TurnReply::Silent, |words| TurnReply::Text(words.into()))
            } else {
                TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: POISONED.into(),
                }
            }
        });
        let d = start(None, "v1", runner, T15);
        let (client, rec) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up");
        send(&d, &client, &in_group("e2", "juno-ext", "/resume"));
        let turns = seen.lock().unwrap().clone();
        let told = turns.iter().find(|r| r.text.contains("Tell them")).unwrap();
        assert!(!told.text.contains("Thursday?"), "{}", told.text);
        let texts = sent_to(&rec, GROUP);
        assert!(texts.iter().any(|t| t.starts_with(sent)), "{texts:?}");
        assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "and still owed");
        stop(d, client);
    }
}

/// The agent leaves the newest message. An older one that is given up after that is still tried.
#[test]
fn a_message_the_agent_left_does_not_hold_back_an_older_one() {
    let phase = Arc::new(Mutex::new("out"));
    let p2 = phase.clone();
    let (runner, seen) = model(move |req| match *p2.lock().unwrap() {
        "well" => TurnReply::Text("Yes, Thursday works.".into()),
        "left" if req.clean_context => TurnReply::Silent,
        "left" => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        },
        _ => unreachable_model(),
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outage_replay.backoff_ms = vec![5 * MINUTE];
    });
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *phase.lock().unwrap() = "left";
    send(&d, &client, &in_group("e2", "juno-ext", "ok, night!"));
    *phase.lock().unwrap() = "out";
    over(&d, 20 * MINUTE);
    *phase.lock().unwrap() = "well";
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Yes, Thursday works."]);
    // Not the first message's own next tries, which are shown the second one before it.
    let mut turns = owed_turns(&seen);
    turns.retain(|turn| turn.starts_with("[harness: owed] These"));
    assert!(!turns.is_empty());
    assert!(turns.iter().all(|t| !t.contains("night!")), "{turns:?}");
    stop(d, client);
}

/// The model refuses a later message. That is no answer to the one before it.
#[test]
fn a_refusal_of_a_later_message_leaves_the_owed_one_owed() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, _) = model(move |req| {
        if req.text.contains("Something else") {
            TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            }
        } else if *w2.lock().unwrap() {
            TurnReply::Text("Yes, Thursday works.".into())
        } else {
            stood_still()
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    over(&d, 5 * MINUTE);
    send(&d, &client, &in_group("e2", "juno-ext", "Something else"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    let sent = sent_to(&rec, GROUP);
    assert_eq!(sent.last().unwrap(), "Yes, Thursday works.", "{sent:?}");
    stop(d, client);
}

/// A try writes with `send_message` and then crashes. That may have been only a note, so the message
/// stays owed and is tried again.
#[test]
fn a_message_a_try_wrote_about_before_it_crashed_is_still_owed() {
    let (runner, seen) = model(|req| match req.text.contains("[harness: owed]") {
        true => panic!("it crashes"),
        false => stood_still(),
    });
    let wrote = runner.clone();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    *wrote.wrote_as.lock().unwrap() = Some("owed:v1:chat:chat-dm:e1".into());
    wrote.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
    over(&d, 5 * HOUR);
    let tries = owed_turns(&seen).len();
    assert!(tries > 3, "{tries}");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    stop(d, client);
}

/// The first try says "on it" and meets an outage. A second message fails for good before the next
/// try, which is shown it and fails too, or ends with nothing to add. "On it" was no answer to the
/// second one, so it stays owed, and so does the first when its try fails.
#[test]
fn what_an_earlier_try_said_does_not_settle_a_later_message() {
    for (ends, left) in [("fails", 2), ("adds nothing", 1)] {
        let phase = Arc::new(Mutex::new("out"));
        let p2 = phase.clone();
        let (runner, _) = model(move |_| match *p2.lock().unwrap() {
            "out" => unreachable_model(),
            "well" => TurnReply::Text("Yes to both.".into()),
            "adds nothing" => TurnReply::Sent,
            _ => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            },
        });
        let wrote = runner.clone();
        let d = start(None, "v1", runner, T15);
        let (client, rec) = connected(&d);
        send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
        *wrote.wrote_as.lock().unwrap() = Some("chat:chat-dm:e1".into());
        wrote.wrote.store(true, std::sync::atomic::Ordering::SeqCst);
        *phase.lock().unwrap() = "poisoned";
        send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
        *phase.lock().unwrap() = ends;
        assert_eq!(later(&d, 20_000), 1, "the first message's next try");
        assert_eq!(
            owed(&d),
            [(GROUP.to_string(), left)],
            "{ends}: the second is owed"
        );
        *phase.lock().unwrap() = "well";
        over(&d, HOUR);
        assert_eq!(sent_to(&rec, GROUP), ["Yes to both."], "{ends}");
        stop(d, client);
    }
}

/// Two messages are owed, and the model refuses the try at the newer one. The older one still gets
/// its own, with no reconnect.
#[test]
fn an_older_message_is_tried_after_the_try_at_a_newer_one_is_refused() {
    let well = Arc::new(Mutex::new(false));
    let w2 = well.clone();
    let (runner, _) = model(move |req| {
        if !*w2.lock().unwrap() {
            stood_still()
        } else if req.text.contains("Friday") {
            TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            }
        } else {
            TurnReply::Text("Thursday works.".into())
        }
    });
    let d = start(None, "v1", runner, T15);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    send(&d, &client, &in_group("e2", "juno-ext", "And Friday?"));
    over(&d, 5 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    let sent = sent_to(&rec, GROUP);
    assert_eq!(sent.last().unwrap(), "Thursday works.", "{sent:?}");
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// Somebody let in only because the sense knows them. The check of who they are can't tell on a
/// later try, whatever the reason. They are still tried again, and answered.
fn answered_after_a_check_that_failed_with(why: i64) {
    let well = Arc::new(Mutex::new(false));
    let (runner, _) = stuck_until(&well, "Yes, Thursday works.");
    // The sense holds the check's deadline against the real time.
    let now = ouro_core::exec::SystemClock.now_ms();
    let d = start(None, "v1", runner, now);
    let mut caps = text_caps();
    caps.actions = vec![ActionName::PersonVouch.as_str().into()];
    let (client, rec) = connect(&d.rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    *rec.action_result.lock().unwrap() = Some(json!({"known": true}));
    send(&d, &client, &in_group("e1", "colleague-ext", "Thursday?"));
    // Given up, and the first round of tries too.
    over(&d, 10 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    *rec.action_error.lock().unwrap() = Some(RpcError::new(why, "couldn't tell"));
    let checks = rec.executed.lock().unwrap().len();
    over(&d, 10 * MINUTE);
    assert!(rec.executed.lock().unwrap().len() > checks, "it was tried");
    *rec.action_error.lock().unwrap() = None;
    *well.lock().unwrap() = true;
    over(&d, HOUR);
    assert_eq!(sent_to(&rec, GROUP), ["Yes, Thursday works."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_check_of_who_wrote_that_failed_in_passing_does_not_end_the_tries() {
    answered_after_a_check_that_failed_with(code::RETRYABLE);
}

/// As when the machine slept through the check's deadline.
#[test]
fn a_check_of_who_wrote_that_failed_for_good_does_not_end_the_tries() {
    answered_after_a_check_that_failed_with(code::TERMINAL);
}

/// Every place is taken when the message's next try is due, and a newer one from its chat already
/// waits for a turn. That turn answers both, so the try isn't queued as well.
#[test]
fn a_chat_that_waits_for_a_turn_answers_what_it_owes_in_that_turn_only() {
    let gate = Arc::new(Gate::default());
    let well = Arc::new(Mutex::new(false));
    let (busy, w2) = (gate.clone(), well.clone());
    let (runner, seen) = model(move |req| {
        if req.session_id.contains("c2") {
            busy.pass();
            TurnReply::Silent
        } else if *w2.lock().unwrap() {
            TurnReply::Text("Yes to both.".into())
        } else {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            }
        }
    });
    let d = start_with(None, "v1", runner, T15, |cfg| cfg.max_queued_turns = 1);
    let (client, rec) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Thursday?"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);
    *well.lock().unwrap() = true;
    client
        .send_inbound(&inbound("chat-dm", "c2", "bob-ext", "b", "a long job"))
        .unwrap();
    gate.wait_reached(1);
    client
        .send_inbound(&in_group("e2", "juno-ext", "And Friday?"))
        .unwrap();
    assert_eq!(d.rig.host.intake_snapshot()["waiting"], 1);
    d.clock.advance(2 * MINUTE);
    assert_eq!(d.rig.host.poll_outage_replays(), 0);
    gate.release();
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(sent_to(&rec, GROUP), ["Yes to both."]);
    let last = seen.lock().unwrap().last().unwrap().text.clone();
    assert!(
        last.contains("Thursday?") && last.contains("And Friday?"),
        "{last}"
    );
    assert!(owed(&d).is_empty());
    assert_eq!(over(&d, 3 * HOUR), 0, "answered once");
    stop(d, client);
}

/// A number that only Kit's contact card ties to them.
const NUMBER: &str = "+15550100001";
/// Another of Kit's, which has a record that only says it was in a group.
const GROUPED: &str = "+15550100002";

/// Contacts that say `0` when it holds an error, and who has [`NUMBER`] otherwise. They can't save
/// the number to Kit's record.
struct Cards(Arc<Mutex<Option<&'static str>>>, Mutex<usize>);

impl Contacts for Cards {
    fn cards(&self, _: &[String]) -> Result<Vec<Card>, String> {
        *self.1.lock().unwrap() += 1;
        match *self.0.lock().unwrap() {
            Some(why) => Err(why.into()),
            None => Ok(vec![Card {
                name: "Kit".into(),
                whose: None,
                addresses: vec![NUMBER.into(), GROUPED.into(), KIT.into()],
                shared: Vec::new(),
            }]),
        }
    }

    fn link(&self, _: &str, _: &str) -> Result<(), String> {
        Err("not saved".into())
    }
}

fn imessage(cfg: &mut HostConfig) {
    cfg.senses[0].transports.push(TransportBinding {
        transport: "imessage".into(),
        trust_ceiling: Trust::Family,
    });
}

/// Kit's message `from` a number was given up, and the daemon that starts next can't read the
/// contacts for `why`. Returns what was sent once they can be read.
fn after_contacts_failed_with(why: &'static str, from: &str) -> Vec<String> {
    let (well, failing) = (Arc::new(Mutex::new(false)), Arc::new(Mutex::new(None)));
    let (runner, _) = stuck_until(&well, "Yes, Thursday works.");
    let d = start_with(None, "v1", runner.clone(), T15, imessage);
    let cards = || Arc::new(Cards(failing.clone(), Mutex::default()));
    d.rig.host.set_contacts(cards(), T);
    let (client, _) = connected(&d);
    let mut message = in_group("e1", from, "Thursday?");
    message.transport = "imessage".into();
    send(&d, &client, &message);
    over(&d, 10 * MINUTE);
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");

    *failing.lock().unwrap() = Some(why);
    *well.lock().unwrap() = true;
    let now = d.clock.now_ms();
    let d = start_with(Some(stop(d, client)), "v1", runner, now, imessage);
    let book = cards();
    d.rig.host.set_contacts(book.clone(), T);
    let (client, rec) = connected(&d);
    over(&d, HOUR);
    assert!(*book.1.lock().unwrap() > 0, "it was tried");
    assert!(sent_to(&rec, GROUP).is_empty());

    *failing.lock().unwrap() = None;
    over(&d, 3 * HOUR);
    let sent = sent_to(&rec, GROUP);
    stop(d, client);
    sent
}

/// As when the Mac with the contacts is asleep: that doesn't say its sender is a stranger.
#[test]
fn contacts_that_could_not_be_read_do_not_end_the_tries() {
    for from in [NUMBER, GROUPED] {
        let sent = after_contacts_failed_with("asleep", from);
        assert_eq!(sent, ["Yes, Thursday works."], "{from}");
    }
}

/// No family member's contacts are kept anywhere any more, so nothing is left to wait for.
#[test]
fn having_no_contacts_ends_the_tries_at_a_stranger() {
    for from in [NUMBER, GROUPED] {
        assert!(after_contacts_failed_with("", from).is_empty(), "{from}");
    }
}

/// `messages` were given up with the contacts read, and the daemon that starts next can't read
/// them, though its model is well.
fn restarted_without_contacts(
    messages: &[InboundParams],
    failing: &Arc<Mutex<Option<&'static str>>>,
) -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    let well = Arc::new(Mutex::new(false));
    let (runner, seen) = stuck_until(&well, "Yes, that works.");
    let d = start_with(None, "v1", runner.clone(), T15, imessage);
    let cards = || Arc::new(Cards(failing.clone(), Mutex::default()));
    d.rig.host.set_contacts(cards(), T);
    let (client, _) = connected(&d);
    for message in messages {
        send(&d, &client, message);
        over(&d, 10 * MINUTE);
    }
    assert_eq!(owed(&d), [(GROUP.to_string(), messages.len())]);
    *failing.lock().unwrap() = Some("asleep");
    *well.lock().unwrap() = true;
    seen.lock().unwrap().clear();
    let now = d.clock.now_ms();
    let d = start_with(Some(stop(d, client)), "v1", runner, now, imessage);
    d.rig.host.set_contacts(cards(), T);
    let (client, rec) = connected(&d);
    (d, client, rec, seen)
}

/// The newer message waits for the contacts, and an older one from someone known doesn't wait with
/// it until nobody owes it an answer any more.
#[test]
fn a_message_that_waits_for_the_contacts_holds_up_no_older_one() {
    let from = |key: &str, who: &str, text: &str| {
        let mut message = in_group(key, who, text);
        message.transport = "imessage".into();
        message
    };
    let messages = [from("e1", KIT, "Thursday?"), from("e2", NUMBER, "Friday?")];
    let failing = Arc::default();
    let (d, client, rec, seen) = restarted_without_contacts(&messages, &failing);
    over(&d, 5 * HOUR);
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    let turns = owed_turns(&seen);
    assert!(turns.iter().all(|t| t.contains("Thursday?")), "{turns:?}");
    assert!(!turns.iter().any(|t| t.contains("Friday?")), "{turns:?}");
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)]);

    *failing.lock().unwrap() = None;
    over(&d, 3 * HOUR);
    assert_eq!(sent_to(&rec, GROUP).len(), 2);
    assert!(owed_turns(&seen).last().unwrap().contains("Friday?"));
    stop(d, client);
}

/// "Scrap that" is never left out of the answer to what it was about.
#[test]
fn what_one_person_wrote_is_answered_together_once_the_contacts_are_read() {
    let messages = [("e1", "Dinner at 7?"), ("e2", "Scrap that")].map(|(key, text)| {
        let mut message = in_group(key, NUMBER, text);
        message.transport = "imessage".into();
        message
    });
    let failing = Arc::default();
    let (d, client, rec, seen) = restarted_without_contacts(&messages, &failing);
    over(&d, 5 * HOUR);
    assert!(sent_to(&rec, GROUP).is_empty());
    *failing.lock().unwrap() = None;
    over(&d, 3 * HOUR);
    assert_eq!(sent_to(&rec, GROUP).len(), 1);
    let turns = owed_turns(&seen);
    let both = |t: &String| t.contains("Dinner at 7?") && t.contains("Scrap that");
    assert!(!turns.is_empty() && turns.iter().all(both), "{turns:?}");
    stop(d, client);
}

/// How each chat app says for certain that nothing of a message was sent.
fn refusals() -> [RpcError; 3] {
    let refused = |code| RpcError::new(code, "offline").nothing_sent();
    [
        refused(code::RETRYABLE),
        refused(code::TERMINAL),
        RpcError::too_late(),
    ]
}

const CAKE: &str = "The cake is ordered.";

/// `c1` hears something, from another session when it is `news`, while the chat app answers every
/// send with `refusal`.
fn refused_reply(
    news: bool,
    refusal: RpcError,
) -> (Daemon, SenseClient, Arc<Recorder>, Seen, Arc<FnRunner>) {
    let (runner, seen) = model(|_| TurnReply::Text(CAKE.into()));
    let d = start_with(None, "v1", runner.clone(), T15, |c| {
        c.outbound_retry_ms = vec![0, 0];
    });
    let (client, rec) = connected(&d);
    *rec.refusal.lock().unwrap() = Some(refusal);
    let about = inbound("chat-dm", "c1", "alice-ext", "k1", "Is the cake ordered?");
    if news {
        let from = ("scheduled:job-1", Trust::Family);
        let host = &d.rig.host;
        (host.put_in_chat("chat", &about, from, None, "job:1:1", "Cake news")).unwrap();
        assert!(host.wait_idle(T));
    } else {
        send(&d, &client, &about);
    }
    (d, client, rec, seen, runner)
}

#[test]
fn a_reply_that_certainly_was_not_sent_goes_out_later_once() {
    for news in [true, false] {
        for refusal in refusals() {
            let (d, client, rec, seen, runner) = refused_reply(news, refusal.clone());
            // Every later try is refused as well, for two hours.
            over(&d, 2 * HOUR);
            assert!(owed_turns(&seen).len() > 2, "{news} {refusal:?}");
            let again = owed_turns(&seen).pop().unwrap();
            assert!(again.contains("they have none of it"), "{again}");
            assert!(again.contains(CAKE), "{again}");

            *rec.refusal.lock().unwrap() = None;
            let before = sent_to(&rec, "c1").len();
            over(&d, 26 * HOUR);
            assert_eq!(sent_to(&rec, "c1")[before..], [CAKE], "{news} {refusal:?}");
            assert!(owed(&d).is_empty());
            over(&d, 8 * 24 * HOUR);
            assert_eq!(sent_to(&rec, "c1").len(), before + 1);
            assert!(runner.friction.lock().unwrap().is_empty());
            stop(d, client);
        }
    }
}

/// The daemon stopped before the next try was due.
#[test]
fn a_reply_that_certainly_was_not_sent_goes_out_once_after_a_restart() {
    for news in [true, false] {
        let (d, client, _, _, runner) = refused_reply(news, refusals()[0].clone());
        let now = d.clock.now_ms();
        let d = start(Some(stop(d, client)), "v1", runner, now);
        let (client, rec) = connected(&d);
        over(&d, 26 * HOUR);
        assert_eq!(sent_to(&rec, "c1"), [CAKE], "{news}");
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

/// The daemon stopped with the send's answer still to come, and the chat app says at the reconnect
/// that no try at it got anywhere.
#[test]
fn a_reply_cut_off_by_a_crash_goes_out_once_when_nothing_of_it_was_sent() {
    for news in [true, false] {
        let no_answer = RpcError::new(code::INTERNAL_ERROR, "stopped");
        let (d, client, _, _, runner) = refused_reply(news, no_answer);
        let now = d.clock.now_ms();
        let d = start_with(Some(stop(d, client)), "v1", runner, now, |c| {
            c.outbound_retry_ms = vec![0, 0];
        });
        let rec = Arc::new(Recorder::default());
        *rec.refusal.lock().unwrap() = Some(refusals()[0].clone());
        let host = &d.rig.host;
        let client = connect_to(host, "chat", "tok-chat", text_caps(), rec.clone());
        assert!(client.wait_connected(T));
        over(&d, 2 * HOUR);
        assert!(!owed(&d).is_empty(), "{news}");
        *rec.refusal.lock().unwrap() = None;
        let before = sent_to(&rec, "c1").len();
        over(&d, 26 * HOUR);
        assert_eq!(sent_to(&rec, "c1")[before..], [CAKE], "{news}");
        assert!(owed(&d).is_empty());
        stop(d, client);
    }
}

/// A phone that can't say whether a message went, until it finds that none of it did.
struct FailedLater(Recorder);

impl SenseHandler for FailedLater {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.outbound(p)
    }
    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::TERMINAL, "not delivered").nothing_sent())
    }
}

#[test]
fn a_reply_a_phone_later_finds_was_never_sent_goes_out_once() {
    let (runner, _) = model(|_| TurnReply::Text(CAKE.into()));
    let d = start_with(None, "v1", runner, T15, |c| {
        c.senses[0] = SenseBinding::new("imessage", "tok-imessage", vec![], true);
        imessage(c);
    });
    let phone = Arc::new(FailedLater(Recorder::default()));
    let refuses = |error| *phone.0.refusal.lock().unwrap() = error;
    refuses(Some(RpcError::new(code::UNCONFIRMED, "no answer")));
    let host = &d.rig.host;
    let client = connect_to(host, "imessage", "tok-imessage", text_caps(), phone.clone());
    assert!(client.wait_connected(T));
    let asked = inbound("imessage", KIT, KIT, "k1", "Is the cake ordered?");
    send(&d, &client, &asked);
    refuses(None);
    let sent = || sent_to(&phone.0, KIT).len();
    let before = sent();

    host.check_sends(&format!("imessage:{KIT}")).unwrap();
    over(&d, 26 * HOUR);
    assert_eq!(sent(), before + 1);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// One refused reply was for both messages, so the next one is too.
#[test]
fn messages_that_shared_a_refused_reply_share_the_one_that_arrives() {
    let (started_tx, started_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let (runner, seen) = model(move |req| {
        if !req.text.contains("[harness: owed]") {
            started_tx.send(()).unwrap();
            continue_rx.lock().unwrap().recv_timeout(T).unwrap();
            assert_eq!(req.cancel.take_steering().len(), 1);
        }
        TurnReply::Text("Yes to both.".into())
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.outbound_retry_ms = vec![0, 0];
    });
    let (client, rec) = connected(&d);
    *rec.refusal.lock().unwrap() = Some(refusals()[0].clone());
    let first = in_group("first", "juno-ext", "Is it on?");
    client.send_inbound(&first).unwrap();
    started_rx.recv_timeout(T).unwrap();
    let during = in_group("during", "juno-ext", "Can I come?");
    client.send_inbound(&during).unwrap();
    continue_tx.send(()).unwrap();
    assert!(d.rig.host.wait_idle(T));
    assert_eq!(owed(&d), [(GROUP.to_string(), 2)]);

    *rec.refusal.lock().unwrap() = None;
    let before = sent_to(&rec, GROUP).len();
    over(&d, 26 * HOUR);
    assert_eq!(sent_to(&rec, GROUP)[before..], ["Yes to both."]);
    let again = owed_turns(&seen).pop().unwrap();
    assert!(again.contains("Is it on?") && again.contains("Can I come?"));
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_reply_that_may_have_arrived_is_not_said_again_by_itself() {
    let may = RpcError::new(code::RETRYABLE, "cut off").may_have_arrived();
    for refusal in [may, RpcError::new(code::UNCONFIRMED, "no answer")] {
        for news in [true, false] {
            let (d, client, rec, seen, runner) = refused_reply(news, refusal.clone());
            *rec.refusal.lock().unwrap() = None;
            let before = sent_to(&rec, "c1").len();
            over(&d, 8 * 24 * HOUR);
            assert_eq!(sent_to(&rec, "c1").len(), before, "{news} {refusal:?}");
            // With no answer at all, the agent is asked once, and told that they may have it.
            let turns = owed_turns(&seen);
            assert!(turns.len() <= 1, "{news} {refusal:?}: {turns:?}");
            let told =
                |turn: &String| turn.contains("it may not have arrived; if it still matters");
            assert!(turns.iter().all(told), "{news} {refusal:?}: {turns:?}");
            assert!(runner.friction.lock().unwrap().is_empty());
            stop(d, client);
        }
    }
}

/// Once a later try may have arrived, nothing says for certain that they have none of it.
#[test]
fn a_later_try_that_may_have_arrived_ends_the_tries() {
    let (d, client, rec, seen, runner) = refused_reply(true, refusals()[0].clone());
    *rec.refusal.lock().unwrap() =
        Some(RpcError::new(code::RETRYABLE, "cut off").may_have_arrived());
    over(&d, 5 * MINUTE);
    let turns = owed_turns(&seen).len();
    assert_eq!(turns, 1);
    *rec.refusal.lock().unwrap() = None;
    let before = sent_to(&rec, "c1").len();
    over(&d, 8 * 24 * HOUR);
    assert_eq!(sent_to(&rec, "c1").len(), before);
    assert_eq!(owed_turns(&seen).len(), turns);
    assert!(runner.friction.lock().unwrap().is_empty());
    stop(d, client);
}

/// Written to before it was tried again, the chat's own turn is told that nothing arrived.
#[test]
fn the_next_turn_hears_that_the_reply_never_arrived() {
    let (d, client, rec, seen, _) = refused_reply(true, refusals()[0].clone());
    *rec.refusal.lock().unwrap() = None;
    let hi = inbound("chat-dm", "c1", "alice-ext", "k2", "Hello?");
    send(&d, &client, &hi);
    let turn = seen.lock().unwrap().last().unwrap().text.clone();
    assert!(turn.contains("they have none of it"), "{turn}");
    assert!(turn.contains(CAKE), "{turn}");
    let before = sent_to(&rec, "c1").len();
    over(&d, 26 * HOUR);
    assert_eq!(sent_to(&rec, "c1").len(), before, "answered together");
    stop(d, client);
}

/// Its first words may be on screen, so nobody is told that none of it arrived.
#[test]
fn a_streamed_reply_refused_as_too_late_is_not_called_unsent() {
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let runner = FnRunner::new(move |req, on_delta| {
        kept.lock().unwrap().push(req.clone());
        on_delta("The cake ");
        TurnReply::Text(CAKE.into())
    });
    let d = start_with(None, "v1", runner.clone(), T15, |c| {
        c.outbound_retry_ms = vec![0, 0];
    });
    let caps = Capabilities {
        streaming_edits: true,
        ..text_caps()
    };
    let rec = Arc::new(Recorder::default());
    *rec.refusal.lock().unwrap() = Some(RpcError::too_late());
    let client = connect_to(&d.rig.host, "chat", "tok-chat", caps, rec.clone());
    assert!(client.wait_connected(T));
    let asks = inbound("chat-dm", "c1", "alice-ext", "k1", "Is the cake ordered?");
    send(&d, &client, &asks);
    let ended = |o: &OutboundParams| o.kind == OutboundKind::StreamFinal;
    assert!(rec.outbound.lock().unwrap().iter().any(ended));
    over(&d, 9 * 24 * HOUR);
    for turn in owed_turns(&seen) {
        assert!(!turn.contains("they have none of it"), "{turn}");
    }
    assert!(runner.friction.lock().unwrap().is_empty());
    stop(d, client);
}

/// Another agent's own ask and the one it passes on for a friend each get a turn at their own
/// trust, whether the host catches up after a restart or a later message comes first.
#[test]
fn asks_a_peer_passes_on_for_different_people_are_owed_apart() {
    const PEER: &str = "did:key:butler";
    let peers = |c: &mut HostConfig| {
        c.senses.push(SenseBinding::new(
            "a2a",
            "tok-a2a",
            vec![TransportBinding {
                transport: "a2a".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    };
    let ask = |key: &str, text: &str, asked: serde_json::Value| {
        let mut p = inbound("a2a", PEER, PEER, key, text);
        p.transport_meta = json!({"peer": true, "asked_by": asked});
        p
    };
    let kit = json!({"name": "Kit", "trust": "friend"});
    let (broken, seen) = model(|req| {
        if req.text.contains("the weather") {
            return TurnReply::Text("Sunny.".into());
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        }
    });
    let d = start_with(None, "v1", broken, T15, peers);
    let (client, _) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    send(&d, &client, &ask("k1", "Open the safe.", kit));
    send(&d, &client, &ask("p1", "And the weather?", json!(null)));
    assert!(
        owed_turns(&seen).is_empty(),
        "Kit's ask is not the peer's to have answered"
    );
    assert_eq!(owed(&d), [(PEER.to_string(), 1)], "and it is still owed");
    send(&d, &client, &ask("p2", "Paint the boat.", json!(null)));
    assert_eq!(owed(&d), [(PEER.to_string(), 2)]);

    let dir = stop(d, client);
    let (fixed, seen) = model(|_| TurnReply::Text("Done.".into()));
    let d = start_with(Some(dir), "v2", fixed, T15 + HOUR, peers);
    let (client, rec) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    wait_for("both answered", || sent_to(&rec, PEER).len() == 2);
    assert!(d.rig.host.wait_idle(T));
    let turns = seen.lock().unwrap().clone();
    let told: Vec<_> = turns
        .iter()
        .map(|r| {
            let about = ["safe", "boat"].map(|word| r.text.contains(word));
            (about, r.sender.effective)
        })
        .collect();
    assert_eq!(
        told,
        [
            ([true, false], Trust::Friend),
            ([false, true], Trust::Family)
        ]
    );
    let sent_since = ["safe", "boat"].map(|word| {
        let turn = turns.iter().find(|r| r.text.contains(word)).unwrap();
        turn.text.contains("Sunny.")
    });
    assert_eq!(
        sent_since,
        [false, true],
        "what the peer was told doesn't count as Kit's answer"
    );
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// A second try at one person's ask quotes nothing another is still owed.
#[test]
fn a_second_try_for_one_person_quotes_nothing_owed_to_another() {
    const PEER: &str = "did:key:butler";
    let peers = |c: &mut HostConfig| {
        c.senses.push(SenseBinding::new(
            "a2a",
            "tok-a2a",
            vec![TransportBinding {
                transport: "a2a".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    };
    let ask = |key: &str, text: &str, name: &str| {
        let mut p = inbound("a2a", PEER, PEER, key, text);
        p.transport_meta = json!({"peer": true, "asked_by": {"name": name, "trust": "friend"}});
        p
    };
    let failed = || TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: POISONED.into(),
    };
    let (broken, _) = model(move |_| failed());
    let d = start_with(None, "v1", broken, T15, peers);
    let (client, _) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    send(&d, &client, &ask("z1", "Move the clinic visit.", "Zoe"));
    send(&d, &client, &ask("k1", "Paint the boat.", "Kit"));
    let dir = stop(d, client);

    let (fixed, seen) = model(move |req| match req.text.contains("clinic") {
        true => failed(),
        false => TurnReply::Text("Done.".into()),
    });
    let d = start_with(Some(dir), "v2", fixed, T15 + HOUR, peers);
    let (client, rec) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    wait_for("Kit is answered", || {
        sent_to(&rec, PEER)
            .iter()
            .any(|text| text.contains("Done."))
    });
    assert!(d.rig.host.wait_idle(T));
    let turns = seen.lock().unwrap();
    assert!(
        !turns
            .iter()
            .any(|t| t.text.contains("boat") && t.text.contains("clinic"))
    );
    drop(turns);
    assert_eq!(owed(&d), [(PEER.to_string(), 1)], "Zoe's is still owed");
    stop(d, client);
}

/// A turn for one person shows nothing owed to another, so it is no reason to leave them waiting.
#[test]
fn an_ask_owed_to_one_person_is_queued_behind_a_turn_for_another() {
    const PEER: &str = "did:key:butler";
    let peers = |c: &mut HostConfig| {
        c.senses.push(SenseBinding::new(
            "a2a",
            "tok-a2a",
            vec![TransportBinding {
                transport: "a2a".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    };
    let ask = |key: &str, text: &str, name: &str| {
        let mut p = inbound("a2a", PEER, PEER, key, text);
        p.transport_meta = json!({"peer": true, "asked_by": {"name": name, "trust": "friend"}});
        p
    };
    let (broken, _) = model(|_| TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: POISONED.into(),
    });
    let d = start_with(None, "v1", broken, T15, peers);
    let (client, _) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    send(&d, &client, &ask("k1", "When is the boat?", "Kit"));
    d.rig.store.set_flag("paused", true, T15).unwrap();
    let dir = stop(d, client);

    let (go, gate) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let (fixed, seen) = model(move |req| {
        if req.text.contains("the weather") {
            let _ = gate.lock().unwrap().recv_timeout(T);
        }
        TurnReply::Text("Done.".into())
    });
    let d = start_with(Some(dir), "v2", fixed, T15 + HOUR, peers);
    let (client, rec) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    assert!(d.rig.host.wait_idle(T));
    d.rig.store.set_flag("paused", false, T15 + HOUR).unwrap();
    client
        .send_inbound(&ask("n1", "And the weather?", "Nora"))
        .unwrap();
    wait_for("Nora's turn runs", || !seen.lock().unwrap().is_empty());
    d.rig.host.replay_owed("a2a");
    let queued = || {
        d.rig
            .sink
            .events()
            .iter()
            .filter(|e| e.name == "owed_replay")
            .count()
    };
    assert_eq!(queued(), 1, "Kit's ask waits behind Nora's");
    d.rig.host.replay_owed("a2a");
    assert_eq!(queued(), 1, "once");
    go.send(()).unwrap();
    wait_for("both answered", || sent_to(&rec, PEER).len() == 2);
    assert!(d.rig.host.wait_idle(T));
    assert!(owed(&d).is_empty());
    stop(d, client);
}

/// What tells one asker from another when messages join a turn also tells them apart when the
/// journal says what is still owed.
#[test]
fn the_journal_and_the_host_agree_on_who_asked() {
    let kit = json!({"trust": "friend", "name": "Kit", "chat": "imessage", "who": "a1"});
    let pairs = [
        (kit.clone(), kit.clone(), true),
        // The message differs each time, and a reference outweighs a name.
        (
            kit.clone(),
            json!({"trust": "friend", "message": "m-2", "who": "a1"}),
            true,
        ),
        (
            kit.clone(),
            json!({"trust": "friend", "name": "Kit", "chat": "imessage"}),
            false,
        ),
        (kit.clone(), json!({"trust": "friend", "who": "b2"}), false),
        (kit.clone(), json!({"trust": "family", "who": "a1"}), false),
        // Two people it says nothing of may be anyone.
        (
            json!({"trust": "friend"}),
            json!({"trust": "friend"}),
            false,
        ),
        // No trust, one that names no level, and something unreadable are all a friend's.
        (
            json!({"trust": " Friend ", "name": " Kit "}),
            json!({"name": "Kit"}),
            true,
        ),
        (
            json!({"trust": "emperor", "name": "Kit"}),
            json!({"name": "Kit"}),
            true,
        ),
        (
            json!({"trust": "emperor", "name": " "}),
            json!("Nora"),
            false,
        ),
        (
            json!({"trust": "friend", "name": "Kit"}),
            json!({"trust": "friend", "name": "kit"}),
            false,
        ),
        (json!(null), json!({"trust": "friend"}), false),
        (json!(null), json!(null), true),
    ];
    let (runner, _) = model(|req| match req.text.contains("the weather") {
        true => TurnReply::Text("Sunny.".into()),
        false => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: POISONED.into(),
        },
    });
    let d = start_with(None, "v1", runner, T15, |c| {
        c.senses.push(SenseBinding::new(
            "a2a",
            "tok-a2a",
            vec![TransportBinding {
                transport: "a2a".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    });
    let (client, _) = connect(&d.rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    for (i, (first, second, same)) in pairs.into_iter().enumerate() {
        // As the host keeps it: somebody it says nothing of is known by the message.
        let key = |asked, n: &str| {
            AskedBy::read(asked)
                .map(|a| ouro_sense_host::identity::asker_key(&a.known_by(&format!("{n}-{i}"))))
        };
        let agree = key(&first, "lost") == key(&second, "told");
        assert_eq!(agree, same, "{first} {second}");
        let peer = format!("did:key:peer-{i}");
        let ask = |n: &str, text: &str, asked: &serde_json::Value| {
            let mut p = inbound("a2a", &peer, &peer, &format!("{n}-{i}"), text);
            p.transport_meta = json!({"peer": true, "asked_by": asked});
            send(&d, &client, &p);
        };
        ask("lost", "Open the safe.", &first);
        ask("told", "And the weather?", &second);
        let left = owed(&d).into_iter().any(|(chat, _)| chat == peer);
        assert_eq!(left, !same, "{first} {second}");
    }
    stop(d, client);
}
