//! A message whose turn failed stays owed until something answers it, and the host makes sure
//! something does, with no new message and no one asking:
//!
//! - when the daemon starts on a new build, each chat that owes gets one turn on its newest
//!   owed message, with the earlier ones as context;
//! - a recovery turn quotes the chat's other owed messages and answers by default;
//! - any later turn in the chat is shown them first;
//! - the owner's turns are told of a chat that has owed for more than ten minutes.
//!
//! The first test has a group whose stored history makes every turn fail from 15:00, a fix installed
//! at 17:00, and the owed messages answered by the new build without any new message from the group.

use crate::common::*;
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::exec::{CancelToken, Clock, ManualClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::HostConfig;
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts, OWED_WINDOW_MS, owed_orientation};
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::{Arc, Mutex, mpsc};

/// 2026-12-20T15:00:00Z, when the group's first message failed.
const T15: u64 = 1_797_778_800_000;
const HOUR: u64 = 60 * 60 * 1000;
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

    // A restart on the same build tries nothing again: it would only fail the same way.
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

/// A chat that owes an answer, held by a pause, on a host whose sends are retried at once.
fn held_by_a_pause() -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    held_by_a_pause_on(fixed_build())
}

fn held_by_a_pause_on(
    (next_build, seen): (Arc<FnRunner>, Seen),
) -> (Daemon, SenseClient, Arc<Recorder>, Seen) {
    let (runner, _) = poisoned_build();
    let d = start(None, "v1", runner, T15);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Still there?"));
    d.rig.store.set_flag("paused", true, T15).unwrap();
    let dir = stop(d, client);

    let d = start_with(Some(dir), "v2", next_build, T15 + HOUR, |cfg| {
        cfg.outbound_retry_ms = vec![0, 0];
    });
    let (client, rec) = connected(&d);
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
    for flag in ["paused", "paused:chat"] {
        let (d, client, rec, _) = held_by_a_pause();
        paused_during_the_next_send(&d, &rec, flag, RpcError::paused("sense is paused"));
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
    let (d, client, rec, _) = held_by_a_pause_on(model(|req| {
        if !req.clean_context {
            return TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: POISONED.into(),
            };
        }
        TurnReply::Text("Sorry, something broke on my side.".into())
    }));
    paused_during_the_next_send(&d, &rec, "paused", RpcError::paused("sense is paused"));
    resume(&d, &rec, "paused");
    assert_eq!(sent_to(&rec, GROUP).len(), 1, "tried once");
    rec.outbound.lock().unwrap().clear();
    resume(&d, &rec, "paused");
    resume(&d, &rec, "paused");
    assert_eq!(sent_to(&rec, GROUP), ["Sorry, something broke on my side."]);
    assert!(owed(&d).is_empty());
    stop(d, client);
}

#[test]
fn a_refusal_a_second_pause_held_is_kept_as_undelivered() {
    let (d, client, rec, seen) = held_by_a_pause_on(model(|_| TurnReply::Refused {
        reason: "declined".into(),
        already_sent: false,
    }));
    paused_during_the_next_send(&d, &rec, "paused", RpcError::paused("sense is paused"));
    resume(&d, &rec, "paused");
    let turn = seen.lock().unwrap()[0].inbound_key.clone().unwrap();
    let sent = d
        .rig
        .store
        .get_side_effect(&format!("out:{turn}:1"))
        .unwrap();
    assert!(sent.is_some_and(|sent| sent.receipt.is_none()));
    resume(&d, &rec, "paused");
    assert_eq!(seen.lock().unwrap().len(), 1, "the refused turn is over");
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
fn an_owed_turn_that_fails_again_gets_a_recovery_turn_and_waits_for_the_next_build() {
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
    let (runner, _) = model(|req| {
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
         replays them when a new build starts, or you can answer them yourself):\n- \"Book \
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
fn a_replay_too_old_to_go_on_with_is_tried_again_only_if_it_was_cut_off() {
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
        let answers = sent_to(&rec, GROUP).len();
        assert_eq!(answers, usize::from(failed.is_none()), "{failed:?}");
        stop(d, client);
    }
}

#[test]
fn a_replay_that_fails_for_good_after_an_outage_is_not_tried_again() {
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
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "for the next build");
    stop(d, client);
}

#[test]
fn a_replay_that_crashes_after_an_outage_is_not_tried_again() {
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
    assert_eq!(owed_turns(&seen).len(), 2, "left for the next build");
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
fn a_reconnect_on_the_build_a_turn_failed_on_does_not_retry_it() {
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
        "still owed, for the next build"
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
            "Since the oldest of them, you sent this chat (newest first); if that already \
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
