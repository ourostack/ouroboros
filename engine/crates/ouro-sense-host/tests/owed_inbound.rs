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
use ouro_arc::ArcStore;
use ouro_core::exec::{Clock, ManualClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts, OWED_WINDOW_MS, owed_orientation};
use ouro_sense_host::runner::{TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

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

#[test]
fn a_message_given_up_in_an_outage_is_answered_at_the_next_connect_on_the_same_build() {
    let down = Arc::new(Mutex::new(true));
    let d2 = down.clone();
    let (runner, _) = model(move |req| {
        if *d2.lock().unwrap() {
            TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "provider unavailable: connection refused".into(),
            }
        } else if req.text.contains("[harness: owed]") {
            TurnReply::Text("Back now: yes.".into())
        } else {
            TurnReply::Text("ok".into())
        }
    });
    let d = start_with(None, "v1", runner.clone(), T15, |c| c.max_turn_attempts = 1);
    let (client, _) = connected(&d);
    send(&d, &client, &in_group("e1", "juno-ext", "Coming tonight?"));
    assert_eq!(owed(&d), [(GROUP.to_string(), 1)], "given up, and owed");

    *down.lock().unwrap() = false;
    client.shutdown();
    let (client, rec) = connected(&d);
    wait_for("answered", || sent_to(&rec, GROUP).len() == 1);
    assert_eq!(sent_to(&rec, GROUP), ["Back now: yes."]);
    assert!(d.rig.host.wait_idle(T));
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
