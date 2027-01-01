//! A turn that fails without an answer gets a recovery turn on a clean context, which answers
//! in the agent's own words or stays quiet. Only the owner ever hears of a failure, privately in
//! their own 1:1: when a replay waits out an outage, or when the recovery turn fails too. No
//! harness text goes into a group or to anyone else.

use crate::common::*;
use ouro_core::exec::Trust;
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

const OWNER_CHAT: &str = "dm;-;owner";
const GROUP: &str = "group;+;abc123";

/// Answers every message, except one that says "fail", which fails with an HTTP 400.
fn failing_on_fail() -> Arc<FnRunner> {
    FnRunner::new(|req, _| {
        if req.text.contains("fail") {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "HTTP 400: The requested model is not supported".into(),
            }
        } else {
            TurnReply::Text(format!("echo: {}", req.text))
        }
    })
}

fn group_message(key: &str, text: &str, name: Option<&str>) -> InboundParams {
    let mut p = inbound("chat-dm", GROUP, "alice-ext", key, text);
    p.transport_meta = json!({
        "is_group": true,
        "participants": ["alice-ext", "bob-ext"],
    });
    if let Some(name) = name {
        p.transport_meta["chat_name"] = json!(name);
    }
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

fn connected(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    (client, rec)
}

/// The owner (alice, Family) has written in her 1:1, so it is known.
fn owner_writes_first(rig: &Rig, client: &SenseClient, rec: &Recorder) {
    client
        .send_inbound(&inbound("chat-dm", OWNER_CHAT, "alice-ext", "o1", "hi"))
        .unwrap();
    wait_for("owner answered", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
}

#[test]
fn a_failed_group_turn_tells_the_owner_in_their_chat_and_says_nothing_in_the_group() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&group_message("g1", "please fail", Some("Test Group")))
        .unwrap();
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty(), "nothing goes to the group");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in Test Group failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying."
    );
    let notice = rec.outbound.lock().unwrap()[1].clone();
    assert_eq!(notice.idempotency_key, "notice:chat:chat-dm:g1:1:1");
    assert_eq!(notice.transport, "chat-dm");
    // Journaled under its key, so a replay never sends it twice.
    let journaled = rig.store.get_side_effect(&notice.idempotency_key).unwrap();
    assert!(journaled.is_some_and(|r| r.receipt.is_some()));
    client.shutdown();
}

#[test]
fn an_unmarked_reaction_in_a_group_does_not_make_it_the_owners_own_chat() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    client
        .send_inbound(&group_message("g1", "hi all", None))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    // The same person, later, in the same group, without a word about what kind of chat it is.
    client
        .send_inbound(&inbound("chat-dm", GROUP, "alice-ext", "g2", "+1"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    // By the sense's name, which is what a message is sent through, not by its transport's.
    let chat = rig.host.owners_own_chat();
    assert_eq!(chat, Some(("chat".into(), OWNER_CHAT.into())));
    client.shutdown();
}

#[test]
fn a_call_the_owner_made_since_is_not_their_own_chat() {
    let mut everyone = friends();
    everyone.push(owner_friend("alice", Trust::Family, "phone", "+15550199"));
    let rig = rig_with_friends(failing_on_fail(), |_| {}, everyone);
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    let (voice, _) = connect(&rig.host, "voice", "tok-voice", text_caps());
    assert!(voice.wait_connected(T));
    voice
        .send_inbound(&inbound("phone", "call-1", "+15550199", "p1", "hello"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let chat = rig.host.owners_own_chat();
    assert_eq!(chat, Some(("chat".into(), OWNER_CHAT.into())));
    voice.shutdown();
    client.shutdown();
}

#[test]
fn repeated_failures_in_the_same_group_tell_the_owner_once_and_flag_the_streak() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    for key in ["g1", "g2", "g3"] {
        client
            .send_inbound(&group_message(key, "fail again", None))
            .unwrap();
        assert!(rig.host.wait_idle(T));
    }
    assert!(sent_to(&rec, GROUP).is_empty());
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1..],
        [
            "A turn in a group chat failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying.",
            // The third failure in a row is a streak, told once on its own.
            "Turns in a group chat have failed 3 times in a row (last: HTTP 400 from the model); \
          something in its history may keep breaking them."
        ]
    );
    client.shutdown();
}

#[test]
fn a_failure_in_the_owners_own_chat_is_told_there_when_recovery_fails_too() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&inbound("chat-dm", OWNER_CHAT, "alice-ext", "o2", "fail"))
        .unwrap();
    wait_for("owner told", || rec.texts().len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "My answer failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered yet. \
         I'll keep trying."
    );
    client.shutdown();
}

/// Where a thread runs in the chat's own session, the notice goes under the message.
#[test]
fn a_notice_goes_under_the_message_the_owner_wrote_in_a_thread() {
    for (chat, who, under) in [
        (OWNER_CHAT, "alice-ext", Some("m-3")),
        ("dm;-;bob", "bob-ext", None),
    ] {
        // A chat is told of once, so each case has its own host.
        let rig = rig_with(failing_on_fail(), |_| {});
        let (client, rec) = connected(&rig);
        owner_writes_first(&rig, &client, &rec);
        let mut message = inbound("chat-dm", chat, who, "f1", "fail");
        message.transport_meta = json!({"message_id": "m-3", "reply_to": {"message_id": "m-1"}});
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
        let sent = rec.outbound.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[1].conversation_id, OWNER_CHAT);
        assert!(
            sent[1].text.contains("couldn't recover"),
            "{}",
            sent[1].text
        );
        assert_eq!(sent[1].in_reply_to.as_deref(), under);
        client.shutdown();
    }
}

#[test]
fn a_notice_goes_in_the_thread_the_owner_wrote_in_and_nowhere_else() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    let from = |chat: &str, who: &str, key: &str, thread: Option<&str>| {
        let mut message = inbound("chat-dm", chat, who, key, "fail");
        message.thread_id = thread.map(Into::into);
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
        let sent = rec.outbound.lock().unwrap().last().unwrap().clone();
        assert_eq!(sent.conversation_id, OWNER_CHAT);
        assert!(sent.text.contains("couldn't recover"), "{}", sent.text);
        assert_eq!(sent.in_reply_to, None);
        sent.thread_id
    };
    let in_thread = from(OWNER_CHAT, "alice-ext", "o2", Some("t-1"));
    assert_eq!(in_thread.as_deref(), Some("t-1"));
    assert_eq!(from("dm;-;bob", "bob-ext", "b1", Some("t-2")), None);
    client.shutdown();

    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    let message = inbound("chat-dm", OWNER_CHAT, "alice-ext", "o2", "fail");
    client.send_inbound(&message).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.outbound.lock().unwrap()[1].thread_id, None);
    client.shutdown();
}

/// On 2026-12-25 an answer went out with `send_message`, the next model call failed, and the owner
/// read that there was no answer.
#[test]
fn a_turn_that_wrote_to_its_chat_before_it_failed_is_never_called_unanswered() {
    for outage in [false, true] {
        let briefs = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&briefs);
        let runner = FnRunner::new(move |req, _| {
            if !req.text.contains("fail") {
                return TurnReply::Text("ok".into());
            }
            seen.lock().unwrap().push(req.text.clone());
            TurnReply::Failed {
                retryable: outage,
                outage,
                detail: "HTTP 400".into(),
            }
        });
        let rig = rig_with(runner.clone(), |c| c.max_turn_attempts = 1);
        let (client, rec) = connected(&rig);
        owner_writes_first(&rig, &client, &rec);
        runner
            .wrote
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut message = inbound("chat-dm", OWNER_CHAT, "alice-ext", "o2", "fail");
        message.thread_id = (!outage).then(|| "t1".into());
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
        assert_eq!(rec.texts().len(), 1, "no notice: {:?}", rec.texts());
        assert!(rig.store.owed_inbound(0).unwrap().is_empty(), "not owed");
        let briefs = briefs.lock().unwrap();
        assert!(briefs.iter().all(|b| !b.contains("nothing was sent")));
        assert_eq!(briefs.len(), if outage { 1 } else { 2 });
        client.shutdown();
    }
}

#[test]
fn a_failure_in_someone_elses_chat_is_told_to_the_owner_not_them() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&inbound("chat-dm", "dm;-;bob", "bob-ext", "b1", "fail"))
        .unwrap();
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, "dm;-;bob").is_empty(), "bob hears nothing");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in my chat with bob failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying."
    );
    client.shutdown();
}

#[test]
fn with_no_owner_chat_known_nothing_is_sent_and_an_alert_is_raised() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);

    client
        .send_inbound(&group_message("g1", "fail", Some("Test Group")))
        .unwrap();
    wait_for("withheld", || {
        rig.sink
            .events()
            .iter()
            .any(|e| e.name == "failure_notice_withheld")
    });
    assert!(rig.host.wait_idle(T));
    assert!(rec.outbound.lock().unwrap().is_empty(), "nothing is sent");
    let alerts = rig.host.take_alerts();
    assert!(
        alerts
            .iter()
            .any(|a| a.kind == "turn_failed_unreported" && a.detail.contains("Test Group")),
        "{alerts:?}"
    );
    client.shutdown();
}

#[test]
fn a_pause_holds_the_owners_failure_notice() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    rig.host.notices().set_paused(true, 1).unwrap();

    client
        .send_inbound(&group_message("g1", "fail", None))
        .unwrap();
    wait_for("withheld", || {
        rig.sink
            .events()
            .iter()
            .any(|e| e.name == "failure_notice_withheld")
    });
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 1, "only the owner's earlier answer");
    client.shutdown();
}

/// Fails as the message asks: `outage`, `snag` (retryable, with a long detail) or `empty`.
fn failing_by_kind() -> Arc<FnRunner> {
    FnRunner::new(|req, _| match req.text.as_str() {
        "outage" => TurnReply::Failed {
            retryable: true,
            outage: true,
            detail: "provider unreachable".into(),
        },
        "snag" => TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: format!("stream reset by peer {}", "x".repeat(200)),
        },
        "empty" => TurnReply::Failed {
            retryable: true,
            outage: false,
            detail: String::new(),
        },
        other => TurnReply::Text(format!("echo: {other}")),
    })
}

fn in_group(conversation: &str, key: &str, text: &str) -> InboundParams {
    let mut p = inbound("chat-dm", conversation, "bob-ext", key, text);
    p.transport_meta = json!({"is_group": true, "chat_name": conversation});
    p
}

#[test]
fn an_outage_is_told_to_the_owner_and_a_snag_waits_quietly_for_its_replay() {
    let rig = rig_with(failing_by_kind(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&in_group("Outage Group", "g1", "outage"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    client
        .send_inbound(&in_group("Snag Group", "g2", "snag"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1..],
        [
            "A turn in Outage Group couldn't reach my model (model unreachable), so I haven't \
          answered there yet; I'll retry when it's back."
        ]
    );
    assert_eq!(rec.texts().len(), 2, "nothing went to either group");
    assert!(
        !rig.sink.events().iter().any(|e| e.name == "recovery_turn"),
        "a turn waiting for its replay is not recovered"
    );
    client.shutdown();
}

#[test]
fn an_abandoned_turn_whose_recovery_fails_tells_the_owner() {
    let rig = rig_with(
        recovering(|_| TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "HTTP 500: overloaded".into(),
        }),
        |c| c.max_turn_attempts = 1,
    );
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&in_group("Quiet Group", "g1", "snag"))
        .unwrap();
    wait_for("owner told", || rec.texts().len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in Quiet Group failed (HTTP 500 from the model) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying."
    );
    client.shutdown();
}

/// Fails a turn that says "fail" or "snag" with an HTTP 400 naming a stored block (or a
/// retryable reset), answers others, and hands a recovery turn to `recover`. Every request is
/// kept as (clean context, text).
type Seen = Arc<Mutex<Vec<(bool, String)>>>;

fn recovering(recover: impl Fn(&str) -> TurnReply + Send + Sync + 'static) -> Arc<FnRunner> {
    recovering_seen(recover).0
}

fn recovering_seen(
    recover: impl Fn(&str) -> TurnReply + Send + Sync + 'static,
) -> (Arc<FnRunner>, Seen) {
    let seen: Seen = Arc::default();
    let kept = seen.clone();
    let runner = FnRunner::new(move |req, _| {
        kept.lock()
            .unwrap()
            .push((req.clean_context, req.text.clone()));
        // A silent recovery leaves quoted failures above the next real message.
        let latest = req.text.rsplit("\n\n").next().unwrap_or_default();
        if req.clean_context {
            recover(&req.text)
        } else if latest.contains("fail") {
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "turn failed: provider refused the request: [stored history item 7] HTTP \
                         400: messages.3.content.0: text content blocks must be non-empty"
                    .into(),
            }
        } else if latest.contains("snag") {
            TurnReply::Failed {
                retryable: true,
                outage: false,
                detail: "stream reset by peer".into(),
            }
        } else {
            TurnReply::Text(format!("echo: {}", req.text))
        }
    });
    (runner, seen)
}

#[test]
fn refusal_during_recovery_closes_an_exhausted_attempt() {
    let (runner, seen) = recovering_seen(|_| TurnReply::Refused {
        reason: "safety".into(),
        already_sent: false,
    });
    let rig = rig_with(runner, |c| c.max_turn_attempts = 1);
    let (client, rec) = connected(&rig);
    client
        .send_inbound(&inbound("chat-dm", OWNER_CHAT, "alice-ext", "one", "snag"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(rec.texts().is_empty(), "the agent tells them itself");
    assert!(rig.store.turn_refused("chat:chat-dm:one").unwrap());
    let tasks = rig.store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].target_conversation_id.as_deref(), Some(OWNER_CHAT));
    assert_eq!(rig.host.replay_owed("chat"), 0);
    client.shutdown();
}

/// Somebody with half an answer is told that the rest isn't coming. In a group, only whoever wrote
/// to the agent is.
#[test]
fn whoever_was_waiting_hears_that_the_provider_blocked_the_turn() {
    let direct = || inbound("chat-dm", OWNER_CHAT, "alice-ext", "one", "hello");
    let overheard = || in_group("chat-orchard", "one", "lovely weather");
    let mentioned = || {
        let mut p = overheard();
        p.transport_meta["bot_mentioned"] = json!(true);
        p
    };
    for (message, already_sent, told) in [
        (direct(), false, true),
        (direct(), true, true),
        (mentioned(), false, true),
        (overheard(), false, false),
        (overheard(), true, true),
    ] {
        let rig = rig_with(
            FnRunner::new(move |_, _| TurnReply::Refused {
                reason: "safety".into(),
                already_sent,
            }),
            |_| {},
        );
        let (client, rec) = connected(&rig);
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
        assert!(rig.store.turn_refused("chat:chat-dm:one").unwrap());
        // Whoever waits hears it from the agent, so no fixed line goes out beside that.
        assert!(rec.texts().is_empty(), "{already_sent} {:?}", rec.texts());
        let task = &rig.store.list_scheduled_tasks().unwrap()[0];
        let target = (task.target_sense.as_deref()).zip(task.target_conversation_id.as_deref());
        let chat = message.conversation_id.as_str();
        assert_eq!(target, told.then_some(("chat", chat)), "{task:?}");
        assert_eq!(task.created_by_session.is_some(), told);
        assert_eq!(
            task.prompt.contains("Tell them now"),
            told,
            "{}",
            task.prompt
        );
        assert!(!task.prompt.contains("hello") && !task.prompt.contains("weather"));
        client.shutdown();
    }
}

/// A message answered late has a journal row for each try. They know it by when they wrote it.
#[test]
fn a_blocked_message_answered_late_is_named_by_when_it_came_in() {
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |_| {});
    let late = format!("{}build:chat:one", ouro_arc::OWED_REPLAY_PREFIX);
    let payload = json!({});
    for (key, at) in [("chat:one", 60_000), (late.as_str(), 7_200_000)] {
        let event = ouro_arc::InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, at).unwrap();
    }
    let to = ouro_sense_host::runner::ReplyTo {
        sense: "chat".into(),
        conversation_id: "orchard".into(),
        message_id: None,
        in_reply_to: None,
    };
    let task = |trust| {
        let waits = ouro_sense_host::runner::Waits {
            to: &to,
            session: "chat:orchard",
            joined: 0,
            group: true,
            reason: "refusal",
            tried: &[],
        };
        let redactor = ouro_core::redact::SecretRedactor::new();
        ouro_sense_host::runner::refusal_notice(
            &rig.store,
            &late,
            "chat",
            None,
            trust,
            Some(waits),
            &redactor,
            8_000_000,
        )
        .unwrap()
    };
    let told = task(Trust::Family);
    assert!(
        told.prompt.contains("at about 1970-01-01T00:01:00Z."),
        "{}",
        told.prompt
    );
    assert_eq!(
        told.trust.as_deref(),
        Some("friend"),
        "a group isn't told as Family is"
    );
    assert!(task(Trust::Acquaintance).target_sense.is_none());
}

#[test]
fn a_model_refusal_answers_once_without_recovery_or_an_owed_replay() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = seen.clone();
    let runner = FnRunner::new(move |req, _| {
        calls.lock().unwrap().push(req.text.clone());
        if req.text.contains("PRIVATE_REQUEST") {
            req.cancel.cancel();
            TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            }
        } else {
            TurnReply::Text("ok".into())
        }
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig);
    let message = inbound("chat-dm", "dm;-;bob", "bob-ext", "b1", "PRIVATE_REQUEST");
    client.send_inbound(&message).unwrap();
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&message).unwrap();
    assert_eq!(rig.host.replay_owed("chat"), 0);
    assert!(rec.texts().is_empty());
    let tasks = rig.store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(!tasks[0].prompt.contains("PRIVATE_REQUEST"));
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:b1")
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("safety")
    );
    client
        .send_inbound(&inbound("chat-dm", "dm;-;bob", "bob-ext", "b2", "hello"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!seen[1].contains("PRIVATE_REQUEST"));
    client.shutdown();
}

const PAUSED: &str = "paused:chat";

#[test]
fn a_refused_turn_tells_once_and_invents_no_delivery_on_a_broken_link() {
    for already_sent in [true, false] {
        let rig = rig_with(
            FnRunner::new(move |_, _| TurnReply::Refused {
                reason: "safety".into(),
                already_sent,
            }),
            |_| {},
        );
        let (client, rec) = connected(&rig);
        *rec.refusal.lock().unwrap() = Some(RpcError::new(code::INTERNAL_ERROR, "closed"));
        // While its sends are paused the agent can't tell them, so the fixed line goes at once.
        rig.store.set_flag(PAUSED, true, 1).unwrap();
        client
            .send_inbound(&inbound("chat-dm", "dm;-;bob", "bob-ext", "b1", "hi"))
            .unwrap();
        assert!(rig.host.wait_idle(T));
        assert_eq!(rec.texts(), [ouro_sense_host::runner::REFUSAL_REPLY]);
        let outbound = rig.store.get_side_effect("out:chat:chat-dm:b1:1").unwrap();
        assert!(outbound.is_none_or(|r| r.receipt.is_none()));
        assert!(rig.store.turn_refused("chat:chat-dm:b1").unwrap());
        assert!(rig.store.owed_inbound(0).unwrap().is_empty());
        client.shutdown();
    }
}

#[test]
fn a_refused_turn_is_answered_by_a_recovery_turn_on_a_clean_context() {
    let (runner, seen) = recovering_seen(|_| TurnReply::Text("Sorry Bob, say that again?".into()));
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    client
        .send_inbound(&inbound("chat-dm", "dm;-;bob", "bob-ext", "b1", "hi"))
        .unwrap();
    wait_for("bob answered", || sent_to(&rec, "dm;-;bob").len() == 1);
    assert!(rig.host.wait_idle(T));

    client
        .send_inbound(&inbound(
            "chat-dm",
            "dm;-;bob",
            "bob-ext",
            "b2",
            "please fail",
        ))
        .unwrap();
    wait_for("bob answered", || sent_to(&rec, "dm;-;bob").len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, "dm;-;bob"),
        ["echo: hi", "Sorry Bob, say that again?"],
        "the recovery's own words, never a canned notice"
    );
    assert_eq!(
        sent_to(&rec, OWNER_CHAT).len(),
        1,
        "the owner isn't bothered"
    );

    let seen = seen.lock().unwrap();
    let (clean, brief) = seen.last().unwrap();
    assert!(clean, "the recovery turn leaves the stored history out");
    for part in [
        "What failed: turn failed: provider refused the request: [stored history item 7] HTTP 400",
        "pointed at `messages.3.content.0` in the request it was sent, which is item 7 of this \
         chat's stored history.",
        "`chat_history` shows it and removes it; once it is out, this chat's next message goes \
         through normally.",
        "> please fail",
        "just now: echo: hi",
        "NO_REPLY",
    ] {
        assert!(brief.contains(part), "{part:?} missing from {brief}");
    }
    assert_eq!(
        seen.iter().filter(|(clean, _)| *clean).count(),
        1,
        "one recovery turn"
    );
    client.shutdown();
}

#[test]
fn a_group_recovery_that_stays_quiet_sends_nothing() {
    let rig = rig_with(recovering(|_| TurnReply::Silent), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&group_message("g1", "please fail", Some("Test Group")))
        .unwrap();
    wait_for("recovered", || {
        rig.sink.events().iter().any(|e| e.name == "recovery_turn")
    });
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty(), "nothing in the group");
    let owed = rig.store.owed_in_chat("chat-dm", GROUP, 0).unwrap();
    assert_eq!(owed.len(), 1, "a silent recovery keeps the original debt");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT).len(),
        1,
        "and nothing to the owner"
    );
    client.shutdown();
}

#[test]
fn another_family_members_failure_is_told_to_the_owner_not_them() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&inbound("chat-dm", "dm;-;erin", "erin-ext", "e1", "fail"))
        .unwrap();
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, "dm;-;erin").is_empty(), "erin hears nothing");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in my chat with erin failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying."
    );
    client.shutdown();
}

#[test]
fn a_group_failure_reaches_the_owner_even_when_another_family_chat_is_more_recent() {
    let rig = rig_with(failing_on_fail(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    client
        .send_inbound(&inbound("chat-dm", "dm;-;erin", "erin-ext", "e1", "hello"))
        .unwrap();
    wait_for("erin answered", || rec.texts().len() == 2);
    assert!(rig.host.wait_idle(T));

    client
        .send_inbound(&group_message("g1", "fail", Some("Test Group")))
        .unwrap();
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, "dm;-;erin").len(),
        1,
        "only erin's own answer"
    );
    assert!(sent_to(&rec, GROUP).is_empty());
    client.shutdown();
}

#[test]
fn with_two_possible_owners_there_is_no_owner_and_nothing_is_sent() {
    let mut friends = friends();
    friends[6]
        .external_ids
        .push(ouro_sense_host::friends::ExternalId {
            provider: "local".into(),
            external_id: "erin".into(),
            tenant_id: None,
        });
    let rig = rig_with_friends(failing_on_fail(), |_| {}, friends);
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    // Not even alice's own chat gets a notice: no one is the owner.
    client
        .send_inbound(&inbound("chat-dm", OWNER_CHAT, "alice-ext", "o2", "fail"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 1, "only alice's earlier answer");
    assert!(
        rig.host
            .take_alerts()
            .iter()
            .any(|a| a.kind == "turn_failed_unreported")
    );
    client.shutdown();
}

#[test]
fn a_recovery_turn_never_carries_an_oversized_message_whole() {
    let (runner, seen) = recovering_seen(|_| TurnReply::Silent);
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    let huge = format!("please fail {}", "ledger row ".repeat(20_000));
    client
        .send_inbound(&inbound("chat-dm", "dm;-;bob", "bob-ext", "b1", &huge))
        .unwrap();
    wait_for("recovered", || {
        rig.sink.events().iter().any(|e| e.name == "recovery_turn")
    });
    assert!(rig.host.wait_idle(T));
    let seen = seen.lock().unwrap();
    let (clean, brief) = seen.last().unwrap();
    assert!(clean);
    assert!(
        brief.chars().count() < 3_500,
        "{} chars",
        brief.chars().count()
    );
    assert!(brief.contains("> please fail ledger row"));
    client.shutdown();
}

#[test]
fn a_recovery_that_cannot_reach_the_model_says_it_could_not_recover() {
    let rig = rig_with(
        recovering(|_| TurnReply::Failed {
            retryable: true,
            outage: true,
            detail: "provider unreachable".into(),
        }),
        |_| {},
    );
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&group_message("g1", "please fail", Some("Test Group")))
        .unwrap();
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty());
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in Test Group failed (model unreachable) and I couldn't recover, so I haven't answered there yet. \
         I'll keep trying."
    );
    client.shutdown();
}

/// A recovery turn that stays quiet, so only what the harness itself says reaches anyone.
fn quiet_failures() -> (Arc<FnRunner>, Seen) {
    recovering_seen(|_| TurnReply::Silent)
}

fn fail_in_group(rig: &Rig, client: &SenseClient, key: &str) {
    client
        .send_inbound(&group_message(key, "please fail", Some("Test Group")))
        .unwrap();
    assert!(rig.host.wait_idle(T));
}

const STREAK_NOTE: &str = "Turns in Test Group have failed 3 times in a row (last: HTTP 400 \
                           from the model); something in its history may keep breaking them.";

#[test]
fn a_chat_failing_three_turns_in_a_row_records_friction_and_tells_the_owner_once() {
    let (runner, seen) = quiet_failures();
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    for key in ["g1", "g2", "g3", "g4"] {
        fail_in_group(&rig, &client, key);
    }
    assert!(sent_to(&rec, GROUP).is_empty(), "nothing in the group");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1..],
        [STREAK_NOTE],
        "one heads-up"
    );
    let friction = runner.friction.lock().unwrap().clone();
    assert_eq!(friction.len(), 1, "{friction:?}");
    assert_eq!(friction[0].component, "sense-host");
    assert!(
        friction[0].symptom.contains("3 turns in a row"),
        "{friction:?}"
    );
    assert!(friction[0].evidence.contains("chat-dm:group;+;abc123"));
    assert!(
        friction[0]
            .evidence
            .contains("HTTP 400: messages.3.content.0")
    );

    let briefs: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(clean, _)| *clean)
        .map(|(_, b)| b.clone())
        .collect();
    assert!(!briefs[0].contains("in a row"), "{}", briefs[0]);
    assert!(briefs[1].contains("This chat has failed 2 turns in a row"));
    assert!(briefs[3].contains("This chat has failed 4 turns in a row"));
    client.shutdown();
}

#[test]
fn a_turn_that_answers_ends_the_streak() {
    let (runner, seen) = quiet_failures();
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    fail_in_group(&rig, &client, "g1");
    fail_in_group(&rig, &client, "g2");
    client
        .send_inbound(&group_message("g3", "hello", Some("Test Group")))
        .unwrap();
    wait_for("answered", || sent_to(&rec, GROUP).len() == 1);
    assert!(rig.host.wait_idle(T));
    fail_in_group(&rig, &client, "g4");
    fail_in_group(&rig, &client, "g5");

    assert!(runner.friction.lock().unwrap().is_empty());
    assert_eq!(sent_to(&rec, OWNER_CHAT).len(), 1, "no heads-up");
    let seen = seen.lock().unwrap();
    let (_, brief) = seen.last().unwrap();
    assert!(
        brief.contains("This chat has failed 2 turns in a row"),
        "{brief}"
    );
    client.shutdown();
}

#[test]
fn the_streak_survives_a_restart() {
    let (runner, _) = quiet_failures();
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);
    fail_in_group(&rig, &client, "g1");
    fail_in_group(&rig, &client, "g2");
    client.shutdown();

    let (runner, _) = quiet_failures();
    let rig = reopen(rig, runner.clone());
    let (client, rec) = connected(&rig);
    fail_in_group(&rig, &client, "g3");
    assert_eq!(runner.friction.lock().unwrap().len(), 1);
    assert_eq!(sent_to(&rec, OWNER_CHAT), [STREAK_NOTE]);
    client.shutdown();
}

/// A reaction kept by an older version doesn't say what kind of chat it came from.
#[test]
fn a_chat_that_never_said_its_kind_is_not_the_owners_own_chat() {
    for (transport, key, direct) in [
        ("teams", "conversation_type", "personal"),
        ("telegram", "chat_type", "private"),
    ] {
        let rig = rig_with_friends(
            failing_by_kind(),
            |c| {
                let binding = TransportBinding {
                    transport: transport.into(),
                    trust_ceiling: Trust::Family,
                };
                let sense = SenseBinding::new(transport, "tok", vec![binding], true);
                c.senses.push(sense);
            },
            vec![owner_friend("alice", Trust::Family, transport, "alice-ext")],
        );
        let (client, _rec) = connect(&rig.host, transport, "tok", text_caps());
        assert!(client.wait_connected(T));
        let mut said = inbound(transport, "alice-direct", "alice-ext", "m1", "hi");
        said.transport_meta = json!({ key: direct });
        client.send_inbound(&said).unwrap();
        assert!(rig.host.wait_idle(T));
        let unsaid = inbound(transport, "quiet-group", "alice-ext", "m2", "+1");
        client.send_inbound(&unsaid).unwrap();
        assert!(rig.host.wait_idle(T));
        let chat = rig.host.owners_own_chat();
        assert_eq!(chat, Some((transport.into(), "alice-direct".into())));
        client.shutdown();
    }
}

/// Teams and Telegram say a chat is a group in their own words, not with `is_group`.
#[test]
fn a_notice_for_the_owner_stays_out_of_the_group_they_last_wrote_in() {
    for (transport, key, group, direct) in [
        ("teams", "conversation_type", "groupChat", "personal"),
        ("teams", "conversation_type", "channel", "personal"),
        ("telegram", "chat_type", "supergroup", "private"),
    ] {
        let rig = rig_with_friends(
            failing_by_kind(),
            |c| {
                let binding = TransportBinding {
                    transport: transport.into(),
                    trust_ceiling: Trust::Family,
                };
                let sense = SenseBinding::new(transport, "tok", vec![binding], true);
                c.senses.push(sense);
            },
            vec![
                owner_friend("alice", Trust::Family, transport, "alice-ext"),
                friend("bob", Trust::Friend, transport, "bob-ext"),
            ],
        );
        let (client, rec) = connect(&rig.host, transport, "tok", text_caps());
        assert!(client.wait_connected(T));
        for (conversation, sender, id, text, kind) in [
            ("alice-direct", "alice-ext", "m1", "hi", direct),
            ("work-group", "alice-ext", "m2", "morning all", group),
            ("bob-direct", "bob-ext", "m3", "outage", direct),
        ] {
            let mut p = inbound(transport, conversation, sender, id, text);
            p.transport_meta = json!({ key: kind });
            client.send_inbound(&p).unwrap();
            assert!(rig.host.wait_idle(T));
        }
        assert_eq!(
            sent_to(&rec, "work-group"),
            ["echo: morning all"],
            "{transport} {group}"
        );
        assert_eq!(
            sent_to(&rec, "alice-direct").len(),
            2,
            "{transport} {group}"
        );
        client.shutdown();
    }
}

#[test]
fn a_group_turn_that_keeps_stalling_is_told_to_the_owner_alone() {
    let runner = FnRunner::new(|req, _| {
        if req.text.contains("hang") {
            std::thread::sleep(T);
        }
        TurnReply::Text(format!("echo: {}", req.text))
    });
    // 10 s: Claude 12-29, ouroboros#5098. Healthy turns stood still for up to 6 s on a busy Windows
    // machine; measured. Its runner asks no model, so to the host its turns are always getting ready.
    let rig = rig_with(runner, |config| config.ready_stall_ms = 10_000);
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&group_message("g1", "please hang", Some("Test Group")))
        .unwrap();
    wait_for("first stall", || {
        let events = rig.sink.events();
        events.iter().any(|e| e.name == "turn_stalled")
    });
    wait_for("owner told", || sent_to(&rec, OWNER_CHAT).len() == 2);
    assert!(rig.host.wait_idle(T));
    assert!(sent_to(&rec, GROUP).is_empty(), "nothing goes to the group");
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in Test Group has got stuck 2 times, so I haven't finished there yet. I'm still \
         trying, with a wait between tries."
    );
    client.shutdown();
}
