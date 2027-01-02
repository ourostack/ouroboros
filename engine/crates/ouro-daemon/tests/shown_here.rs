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

/// Mum writes in `chat`, which `people` read.
fn group(d: &Daemon, chat: &str, people: &[&str], at_ms: u64) {
    let people: Vec<_> = people
        .iter()
        .map(|id| format!("{id}@example.com"))
        .collect();
    let payload = json!({"sense_id": "imessage", "params": {
        "conversation_id": chat, "transport": "imessage",
        "sender_external_id": "Mum@example.com",
        "content_blocks": [{"kind": "text", "text": "hello all"}],
        "transport_meta": {"is_group": true, "participant_count": people.len(),
            "participants": people}}});
    let event = ouro_arc::InboundEvent {
        transport: "imessage",
        idempotency_key: &format!("imessage:{chat}:{at_ms}"),
        payload: &payload,
    };
    let arc = d.arc_store().unwrap();
    arc.record_inbound(&event, at_ms).unwrap();
}

/// A job that writes to `chat`, asked for in the owner's.
fn job_for(home: &Home, id: &str, chat: Option<&str>) {
    let task = json!({"id": id, "title": "Ask", "prompt": "Ask how they are",
        "schedule": AT, "next_run_ms": T1430 + 3_600_000, "last_run_ms": null, "enabled": true,
        "one_shot": true, "target_sense": chat.map(|_| "imessage"), "target_conversation_id": chat,
        "created_by_session": "imessage:chat-pat", "status": "active", "trust": "family"});
    let arc = home.d.arc_store().unwrap();
    arc.create_scheduled_task(&serde_json::from_value(task).unwrap())
        .unwrap();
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
fn a_limit_comes_with_what_the_one_who_set_it_has_written_since() {
    let quiet = "don't write me until the boat is fixed";
    let about_herself = |id: &str, text: &str| {
        let who = format!("friend-{id}");
        let mut kept = limit(&who, &who, text, None);
        kept["evidence"] = json!([{"room": format!("imessage:chat-{id}"), "at": AT}]);
        kept["secret"] = json!(false);
        kept
    };
    let home = home(|_, _| {
        json!([
            about_herself("Mum", quiet),
            about_herself("Kit", "no calls"),
            mums("imessage:chat-Mum")
        ])
    });
    let wrote = |id: &str, after: u64, text: &str| {
        home.clock.advance(T1430 + after - home.d.clock().now_ms());
        inbound(&home.d, id, "chat-Mum", "Mum@example.com", None, text);
    };
    let day = 86_400_000;
    for (n, text) in ["good morning", "why so quiet?", "tell me things!", "ha"]
        .iter()
        .enumerate()
    {
        wrote(&format!("since-{n}"), day + n as u64 * 60_000, text);
    }
    wrote(
        "later",
        2 * day,
        &format!("film was good {}", "x".repeat(400)),
    );

    let seen = home.sees("imessage:chat-pat", Some("owner"));
    assert!(
        seen.contains(&format!(
            "- About Mum, on 2026-12-20T14:30:00Z: \"{quiet}\""
        )),
        "{seen}"
    );
    // Not the message it was set in, which came the same second.
    let since = "- Mum has sent you 5 messages on 2 days since 2026-12-20T14:30:00Z. The latest:\n  \
         - 2026-12-22T14:30:00Z, imessage chat with Mum: \"film was good xx";
    assert!(seen.contains(since), "{seen}");
    assert!(
        seen.contains("x…\"\n") && seen.contains(": \"ha\""),
        "{seen}"
    );
    assert!(!seen.contains("why so quiet?"), "only the latest: {seen}");
    // Kit has written nothing since, and his limit is there as ever.
    assert!(
        seen.contains("- About Kit, on ") && !seen.contains("Kit has sent"),
        "{seen}"
    );
    // Mum's own chat has her words already.
    let seen = home.chat("Mum");
    assert!(seen.contains("Mum has sent you 5 messages"), "{seen}");
    assert!(!seen.contains("The latest:"), "{seen}");
    // Pia isn't shown the chat where Mum asked to keep something from her.
    let seen = home.chat("Pia");
    assert!(
        seen.contains(quiet) && !seen.contains("Mum has sent"),
        "{seen}"
    );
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
    // Said where Pia and Kit read along, so both heard it. Without Pia there, she didn't.
    for (there, hears) in [
        (["Mum", "Pia", "Kit"].as_slice(), true),
        (&["Mum", "Kit"], false),
    ] {
        let home = home(|_, d| {
            group(d, "chat-Mum", there, T1430 + 5);
            let mut kept = mums("imessage:chat-Mum");
            kept["evidence"][0]["at"] = json!("2026-12-20T14:30:00.005Z");
            json!([kept])
        });
        let seen = home.chat("Pia");
        assert_eq!(seen.contains(SECRET), hears, "{there:?}: {seen}");
    }
}

#[test]
fn a_job_for_a_group_with_somebody_unknown_in_it_is_shown_nothing_kept() {
    let home = home(|_, d| {
        group(d, "chat-group", &["pat", "stranger"], T1430 + 5);
        json!([mums("imessage:chat-Mum")])
    });
    job_for(&home, "for-group", Some("chat-group"));
    job_for(&home, "for-nobody-yet", Some("chat-new"));
    job_for(&home, "for-pat", Some("chat-pat"));
    for (job, shows) in [
        ("for-group", false),
        ("for-nobody-yet", false),
        ("for-pat", true),
    ] {
        let seen = home.sees(&format!("scheduled:{job}"), None);
        assert_eq!(seen.contains(SECRET), shows, "{job}: {seen}");
        assert_eq!(seen.contains(LIMIT), shows, "{job}: {seen}");
    }
}

#[test]
fn a_job_handed_off_to_answer_somebody_is_shown_what_they_may_see() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    job_for(&home, "answers-pia", None);
    let arc = home.d.arc_store().unwrap();
    let job = json!({"asker": "habit:round", "job": "Ask", "done_when": "asked",
        "answer_to": {"sense": "imessage", "conversation_id": "chat-Pia"}});
    arc.put_record(ouro_arc::KIND_HAND_OFFS, "answers-pia", &job)
        .unwrap();
    let seen = home.sees("scheduled:answers-pia", None);
    assert!(!seen.contains(SECRET) && !seen.contains(LIMIT), "{seen}");
}

#[test]
fn a_limit_that_starts_later_is_kept_by_then() {
    let home = home(|_, _| {
        let mut later = mums("imessage:chat-Mum");
        later["validFrom"] = json!("2026-12-25T00:00:00.000Z");
        json!([later])
    });
    assert!(!home.chat("Pia").contains(SECRET));
}

/// Pia read that there is something not to tell her, which doesn't give her the chat that says what.
#[test]
fn hearing_of_a_secret_does_not_open_the_chat_it_was_told_in() {
    let home = home(|_, d| {
        group(d, "chat-group", &["Mum", "Pia"], T1430 + 5);
        let mut kept = mums("imessage:chat-Mum");
        let again = json!({"room": "imessage:chat-group", "at": "2026-12-20T14:30:00.005Z"});
        kept["evidence"].as_array_mut().unwrap().push(again);
        json!([kept])
    });
    let seen = home.chat("Pia");
    assert!(!seen.contains(SECRET) && seen.contains(LIMIT), "{seen}");
}

/// Each machine has its own way to write one chat.
#[test]
fn a_chat_written_another_way_is_the_same_chat() {
    let home = home(|_, _| json!([mums("imessage:any;-;chat-Mum")]));
    assert!(!home.chat("Pia").contains(SECRET));
    // The owner's, as another machine writes it, and by an address nobody has written from yet.
    for (job, chat) in [
        ("other-way", "iMessage;-;chat-pat"),
        ("by-address", "any;-;pat@example.com"),
    ] {
        job_for(&home, job, Some(chat));
        let seen = home.sees(&format!("scheduled:{job}"), None);
        assert!(
            seen.contains(SECRET) && seen.contains(LIMIT),
            "{job}: {seen}"
        );
    }
}
