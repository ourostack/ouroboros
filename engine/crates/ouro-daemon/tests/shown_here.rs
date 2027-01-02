//! What somebody asked the agent to keep isn't shown in a chat that reaches whom it is kept from,
//! and neither is that they asked.

use crate::one_being::{
    Recording, bundle, delivered, impressions, inbound, limit, turn_context, write,
};
use ouro_core::{ManualClock, Trust};
use ouro_daemon::{Daemon, TurnRequest};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// 2026-12-20T14:30:00Z.
const T1430: u64 = 1_797_777_000_000;
const AT: &str = "2026-12-20T14:30:00.000Z";
const SECRET: &str = "the harbour hall is booked for the sixtieth";
const LIMIT: &str = "don't tell Pia about the party";

struct Home {
    d: Daemon,
    clock: Arc<ManualClock>,
    _dir: tempfile::TempDir,
}

/// Pat owns the agent. Mum, Pia and Kit are Family too. In her own chat, Mum had the agent write
/// to Kit about the party, and `kept` is what friends has of what was said.
fn home(kept: impl FnOnce(&Path, &Daemon) -> Value) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let person = |id: &str, ids: Value| {
        let friend = json!({"id": format!("friend-{id}"), "name": id, "kind": "human",
            "trustLevel": "family", "externalIds": ids});
        write(
            &root,
            &format!("friends/friend-{id}.json"),
            &friend.to_string(),
        );
    };
    for id in ["Mum", "Pia", "Kit"] {
        person(
            id,
            json!([{"provider": "imessage", "externalId": format!("{id}@example.com")}]),
        );
    }
    person(
        "owner",
        json!([{"provider": "local", "externalId": "pat"},
        {"provider": "imessage", "externalId": "pat@example.com"}]),
    );
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    for id in ["Mum", "Pia", "Kit", "pat"] {
        let (chat, from) = (format!("chat-{id}"), format!("{id}@example.com"));
        inbound(&d, id, &chat, &from, None, "hello");
    }
    let kept = kept(&root, &d);
    impressions(&root, "a", kept);
    clock.advance(1000);
    delivered(
        &d,
        "tool:send_message:imessage:chat-Mum:toolu_1:abcd",
        "chat-Kit",
        SECRET,
    );
    clock.advance(1000);
    Home {
        d,
        clock,
        _dir: dir,
    }
}

/// `LIMIT` about Pia in Mum's words, said in `room`.
fn mums(room: &str) -> Value {
    let mut kept = limit("friend-Pia", "friend-Mum", LIMIT, None);
    kept["evidence"] = json!([{"room": room, "at": AT}]);
    kept["secret"] = json!(true);
    kept
}

impl Home {
    fn sees(&self, session: &str, friend: Option<&str>) -> String {
        self.clock.advance(1);
        let model = Recording(Mutex::new(Vec::new()));
        let mut req = TurnRequest::new(session, "anything new?");
        req.trust = Trust::Family;
        req.friend_id = friend.map(|id| format!("friend-{id}"));
        self.d.run_turn(&req, &model).unwrap();
        turn_context(&model.0.into_inner().unwrap()[0])
    }

    fn chat(&self, who: &str) -> String {
        self.sees(&format!("imessage:chat-{who}"), Some(who))
    }
}

#[test]
fn what_somebody_asked_to_keep_is_not_shown_where_that_person_reads() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let seen = home.chat("Pia");
    assert!(!seen.contains(SECRET), "{seen}");
    // Kit isn't whom it is kept from.
    let seen = home.chat("Kit");
    assert!(seen.contains(LIMIT), "{seen}");
}

#[test]
fn the_limit_is_not_shown_there_either() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let with = home.chat("Pia");
    assert!(!with.contains(LIMIT), "{with}");
    // What does show there is the same when nothing is kept.
    let fixed = |seen: &str| {
        let line = seen
            .lines()
            .find(|l| l.starts_with("here you aren't shown"));
        line.expect("the fixed line").to_owned()
    };
    let nothing_kept = self::home(|_, _| json!([]));
    assert_eq!(fixed(&with), fixed(&nothing_kept.chat("Pia")));
}

#[test]
fn the_owners_own_chat_still_sees_all_of_it() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    for seen in [
        home.sees("imessage:chat-pat", Some("owner")),
        home.sees("habit:round", None),
    ] {
        assert!(seen.contains(SECRET) && seen.contains(LIMIT), "{seen}");
        assert!(!seen.contains("here you aren't shown"), "{seen}");
    }
}

#[test]
fn a_worry_of_the_agents_own_holds_nothing_back() {
    let home = home(|_, _| {
        let mut guess = mums("imessage:chat-Mum");
        guess["basis"] = json!("inferred");
        let mut own = mums("imessage:chat-Mum");
        own["id"] = json!("i-2");
        own["saidBy"] = json!("agent");
        json!([guess, own])
    });
    let seen = home.chat("Pia");
    assert!(seen.contains(SECRET), "{seen}");
}

#[test]
fn a_limit_on_how_to_treat_somebody_or_one_that_is_over_keeps_nothing() {
    for (field, value) in [("secret", json!(false)), ("validUntil", json!(AT))] {
        let home = home(|_, _| {
            let mut limit = mums("imessage:chat-Mum");
            limit[field] = value;
            json!([limit])
        });
        let seen = home.chat("Pia");
        assert!(seen.contains(SECRET), "{field}: {seen}");
    }
}

#[test]
fn what_somebody_keeps_for_themselves_is_kept_from_everybody_else() {
    let home = home(|_, _| {
        let mut own = mums("imessage:chat-Mum");
        own["about"] = json!({"person": "friend-Mum"});
        json!([own])
    });
    for who in ["Pia", "Kit"] {
        let seen = home.chat(who);
        assert!(!seen.contains(LIMIT), "{who}: {seen}");
    }
    assert!(!home.chat("Pia").contains(SECRET));
    assert!(home.chat("Mum").contains(LIMIT));
}

/// A job that will write to Pia has her as a reader, though Mum asked for it in her own chat.
#[test]
fn a_job_that_writes_to_somebody_is_shown_what_they_may_see() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let task = json!({"id": "for-pia", "title": "Ask Pia", "prompt": "Ask how she is",
        "schedule": AT, "next_run_ms": T1430 + 3_600_000, "last_run_ms": null, "enabled": true,
        "one_shot": true, "target_sense": "imessage", "target_conversation_id": "chat-Pia",
        "created_by_session": "imessage:chat-Mum", "status": "active", "trust": "family"});
    let arc = home.d.arc_store().unwrap();
    arc.create_scheduled_task(&serde_json::from_value(task).unwrap())
        .unwrap();
    let seen = home.sees("scheduled:for-pia", None);
    assert!(!seen.contains(SECRET) && !seen.contains(LIMIT), "{seen}");
}

#[test]
fn somebody_who_was_there_can_hear_it_again() {
    let group = |d: &Daemon, people: &[&str]| {
        let people: Vec<_> = people
            .iter()
            .map(|id| format!("{id}@example.com"))
            .collect();
        let payload = json!({"sense_id": "imessage", "params": {
            "conversation_id": "chat-Mum", "transport": "imessage",
            "sender_external_id": "Mum@example.com",
            "content_blocks": [{"kind": "text", "text": LIMIT}],
            "transport_meta": {"is_group": true, "participant_count": people.len(),
                "participants": people}}});
        let arc = d.arc_store().unwrap();
        let event = ouro_arc::InboundEvent {
            transport: "imessage",
            idempotency_key: "imessage:group",
            payload: &payload,
        };
        arc.record_inbound(&event, T1430 + 5).unwrap();
    };
    // Said where Pia and Kit read along, so both heard it. Without Pia there, she didn't.
    for (there, hears) in [
        (["Mum", "Pia", "Kit"].as_slice(), true),
        (&["Mum", "Kit"], false),
    ] {
        let home = home(|_, d| {
            group(d, there);
            let mut kept = mums("imessage:chat-Mum");
            kept["evidence"][0]["at"] = json!("2026-12-20T14:30:00.005Z");
            json!([kept])
        });
        let seen = home.chat("Pia");
        assert_eq!(seen.contains(SECRET), hears, "{there:?}: {seen}");
    }
}
