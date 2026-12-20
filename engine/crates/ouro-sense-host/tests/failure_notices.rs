#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A failed turn's notice goes only to the owner, in their own 1:1: never into a group, and
//! never to anyone else.

mod common;

use common::*;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::Arc;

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
        "A turn in Test Group failed (HTTP 400 from the model), so I didn't answer there."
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
fn repeated_failures_in_the_same_group_tell_the_owner_once() {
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
        ["A turn in a group chat failed (HTTP 400 from the model), so I didn't answer there."]
    );
    client.shutdown();
}

#[test]
fn a_failure_in_the_owners_own_chat_is_told_there_as_before() {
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
        "I hit a problem answering that and couldn't finish."
    );
    client.shutdown();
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
        "A turn in my chat with bob failed (HTTP 400 from the model), so I didn't answer there."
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
fn every_kind_of_failure_in_a_group_goes_to_the_owner_briefly() {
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
    let told = sent_to(&rec, OWNER_CHAT);
    assert_eq!(
        told[1],
        "A turn in Outage Group couldn't reach my model (model unreachable), so I haven't \
         answered there yet; I'll retry when it's back."
    );
    let snag = format!(
        "A turn in Snag Group hit a temporary snag (stream reset by peer {}\u{2026}), so I \
         haven't answered there yet; I'll retry shortly.",
        "x".repeat(59)
    );
    assert_eq!(told[2], snag);
    assert_eq!(rec.texts().len(), 3, "nothing went to either group");
    client.shutdown();
}

#[test]
fn an_abandoned_group_turn_tells_the_owner_it_stopped() {
    let rig = rig_with(failing_by_kind(), |c| c.max_turn_attempts = 1);
    let (client, rec) = connected(&rig);
    owner_writes_first(&rig, &client, &rec);

    client
        .send_inbound(&in_group("Quiet Group", "g1", "empty"))
        .unwrap();
    wait_for("owner told", || rec.texts().len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        sent_to(&rec, OWNER_CHAT)[1],
        "A turn in Quiet Group failed again (no reason given), so I've stopped trying and \
         didn't answer there."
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
        "A turn in my chat with erin failed (HTTP 400 from the model), so I didn't answer there."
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
