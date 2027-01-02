//! What somebody asked the agent to keep isn't shown in a chat that reaches whom it is kept from,
//! and neither is that they asked.

use crate::one_being::{
    CallsFirst, Recording, bundle, delivered, impressions, inbound, limit, turn_context, write,
};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    ContentBlock, ManualClock, Message, ToolCall, ToolContext, ToolExecutor as _, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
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
    let d = d.with_messages_home(dir.path());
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
        self.told(session, friend, "anything new?")
    }

    /// What a turn that `says` something is shown.
    fn told(&self, session: &str, friend: Option<&str>, says: &str) -> String {
        self.clock.advance(1);
        let model = Recording(Mutex::new(Vec::new()));
        let mut req = TurnRequest::new(session, says);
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

/// What a turn of `session` is sent after `who` had it call `tool`.
fn after(home: &Home, session: &str, who: &str, tool: &str, input: &Value) -> Message {
    home.clock.advance(1);
    let model = CallsFirst(Mutex::new(Vec::new()), format!("/tool {tool} {input}"));
    let mut req = TurnRequest::new(session, "go on");
    req.trust = Trust::Family;
    req.friend_id = Some(format!("friend-{who}"));
    home.d.run_turn(&req, &model).unwrap();
    let seen = model.0.into_inner().unwrap();
    assert!(seen.len() > 1, "{tool} made no second step");
    seen[1].messages.last().unwrap().clone()
}

/// What `tool` answers to `who`, in a turn of `session`.
fn called(home: &Home, session: &str, who: &str, tool: &str, input: Value) -> String {
    let sent = after(home, session, who, tool, &input);
    let blocks = &sent.content;
    let result = blocks.iter().find_map(|block| match block {
        ContentBlock::ToolResult { content, .. } => Some(content.clone()),
        _ => None,
    });
    let result: String = result.unwrap();
    assert!(!result.contains("unknown tool"), "{result}");
    result
}

fn answer(home: &Home, who: &str, tool: &str, input: Value) -> String {
    called(home, &format!("imessage:chat-{who}"), who, tool, input)
}

/// What both searches find in `friend`'s chat.
fn found(home: &Home, friend: &str, query: &str) -> String {
    let query = json!({"query": query});
    ["look_up", "desk_search"]
        .map(|tool| answer(home, friend, tool, query.clone()))
        .concat()
}

#[test]
fn a_search_does_not_find_what_was_noted_from_a_held_chat() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let note = |from: &str, text: &str| {
        let wrote = answer(&home, from, "desk_record_write", json!({"text": text}));
        assert!(wrote.contains("appended"), "{wrote}");
    };
    note("Mum", "The marquee for the sixtieth comes on Friday");
    note("Kit", "Kit wants a marquee for the bakery stall");
    let seen = found(&home, "Kit", "marquee");
    assert!(seen.contains("sixtieth"), "{seen}");
    let seen = found(&home, "Pia", "marquee");
    assert!(
        seen.contains("bakery stall") && !seen.contains("sixtieth"),
        "{seen}"
    );
    // Nor does the file's other line come up for a word only the held one has.
    let seen = answer(&home, "Pia", "look_up", json!({"query": "Friday"}));
    assert!(!seen.contains("bakery stall"), "{seen}");
    let seen = answer(&home, "Pia", "look_up", json!({}));
    assert!(
        seen.contains("bakery stall") && !seen.contains("Friday"),
        "{seen}"
    );
}

#[test]
fn a_search_does_not_find_a_record_made_in_a_held_chat() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let arc = home.d.arc_store().unwrap();
    for from in ["Mum", "Kit"] {
        let promise = json!({"content": format!("order {from}'s balloons"), "status": "pending",
            "createdAt": AT, "origin": {"friendId": format!("friend-{from}"),
                "channel": "imessage", "key": format!("chat-{from}")}});
        arc.put_record("obligations", from, &promise).unwrap();
        let line = json!({"who": from, "words": format!("{from} likes balloons"),
            "createdAt": AT, "session": format!("imessage:chat-{from}")});
        arc.put_record("kept_words", from, &line).unwrap();
    }
    let seen = found(&home, "Kit", "balloons");
    assert!(seen.contains("order Mum's balloons"), "{seen}");
    assert!(seen.contains("Mum likes balloons"), "{seen}");
    let seen = found(&home, "Pia", "balloons");
    assert!(seen.contains("order Kit's balloons"), "{seen}");
    assert!(!seen.contains("Mum"), "{seen}");
}

#[test]
fn who_reads_a_terminal_is_known_to_its_tools() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let arc = home.d.arc_store().unwrap();
    let promise = json!({"content": "order balloons", "status": "pending", "createdAt": AT,
        "origin": {"friendId": "friend-Mum", "channel": "imessage", "key": "chat-Mum"}});
    arc.put_record("obligations", "b", &promise).unwrap();
    for (friend, sees) in [("Pia", false), ("owner", true)] {
        let query = json!({"query": "balloons"});
        let seen = called(&home, "cli:main", friend, "look_up", query);
        assert_eq!(seen.contains("order balloons"), sees, "{seen}");
    }
}

#[test]
fn the_tools_that_read_other_chats_leave_a_held_one_out() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    job_for(&home, "check-in", None);
    let hall = json!({"title": "Ring the hall", "prompt": "Ask for the key",
        "run_at": "2026-12-21T09:00:00Z"});
    let made = answer(&home, "Mum", "schedule_task", hall);
    assert!(made.contains("Ring the hall"), "{made}");

    for (who, sees) in [("Kit", true), ("Pia", false)] {
        let seen = answer(&home, who, "list_scheduled_tasks", json!({}));
        assert_eq!(seen.contains("Ring the hall"), sees, "{who}: {seen}");
        assert!(seen.contains("check-in"), "{who}: {seen}");
        for input in [json!({}), json!({"session": "imessage:chat-Kit"})] {
            let seen = answer(&home, who, "peek_session", input);
            assert_eq!(seen.contains(SECRET), sees, "{who}: {seen}");
            assert!(seen.contains("hello"), "{who}: {seen}");
        }
        let input = json!({"session": "imessage:chat-Mum"});
        let seen = answer(&home, who, "peek_session", input);
        assert_eq!(seen.contains("hello"), sees, "{who}: {seen}");
        // Whether or not anything is left out, it says that something may be.
        let seen = answer(&home, who, "peek_session", json!({}));
        assert!(seen.contains("aren't shown"), "{who}: {seen}");
    }
    // A held entry on top doesn't hide the one below it.
    let input = json!({"limit": 1, "until": "2026-12-20T14:30:01.500Z"});
    let seen = answer(&home, "Pia", "peek_session", input);
    assert!(seen.contains("hello"), "{seen}");
}

#[test]
fn a_held_session_answers_as_one_that_does_not_exist() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let peek = |input: Value| answer(&home, "Pia", "peek_session", input);
    let held = peek(json!({"session": "imessage:chat-Mum"}));
    let none = peek(json!({"session": "imessage:chat-Zoe"}));
    assert_eq!(held, none.replace("chat-Zoe", "chat-Mum"));
    assert!(!none.contains("Mum"), "{none}");

    // Nor do a message's id or the time of one tell of it.
    let all = answer(
        &home,
        "Kit",
        "peek_session",
        json!({"session": "imessage:chat-Mum"}),
    );
    let all: Value = serde_json::from_str(&all).unwrap();
    let id = all["newest_first"][0]["id"].as_str().unwrap();
    for field in ["message", "since", "until"] {
        let held = peek(json!({field: id}));
        let none = peek(json!({field: "nope.9.0"}));
        assert_eq!(held.replace(id, "nope.9.0"), none);
    }
}

#[test]
fn a_habit_or_a_job_asked_for_in_a_held_chat_is_not_listed() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let arc = home.d.arc_store().unwrap();
    for (who, what) in [("Mum", "balloon-check"), ("Kit", "oven-check")] {
        let origin = json!({"kind": "requested", "by": format!("friend-{who}"),
            "chat": format!("imessage:chat-{who}"), "at_ms": T1430});
        let habit = json!({"id": what, "body": format!("Do the {what}"),
            "frontmatter": {"title": what, "cadence": "1d", "status": "active",
                "habit_origin": origin.to_string()}});
        arc.put_record("habits", what, &habit).unwrap();
    }
    // An older record says only which session made it.
    job_for(&home, "check-in", None);
    let mut task = arc.get_scheduled_task("check-in").unwrap().unwrap().body;
    task.id = "hall-key".into();
    task.created_by_session = Some("imessage:chat-Mum".into());
    arc.create_scheduled_task(&task).unwrap();

    for (who, sees) in [("Kit", true), ("Pia", false)] {
        let listed = answer(&home, who, "list_scheduled_tasks", json!({}));
        let looked = answer(&home, who, "look_up", json!({"query": "check"}));
        for seen in [&listed, &looked] {
            assert!(seen.contains("oven-check"), "{who}: {seen}");
            assert_eq!(seen.contains("balloon-check"), sees, "{who}: {seen}");
        }
        assert_eq!(listed.contains("hall-key"), sees, "{who}: {listed}");
        for id in ["balloon-check", "hall-key"] {
            let seen = answer(&home, who, "list_scheduled_tasks", json!({"id": id}));
            assert_eq!(!seen.contains("found"), sees, "{who}: {seen}");
        }
    }
}

#[test]
fn an_approved_turn_after_a_restart_is_shown_nothing_kept() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let root = home.d.bundle().root().to_path_buf();
    drop(home.d);
    let start = || {
        let asks = crate::boot::Danger(Arc::default());
        let d = Daemon::open(&root).unwrap().with_tools(Box::new(asks));
        d.with_clock(home.clock.clone())
    };
    let d = start();
    let mut req = TurnRequest::new("cli:main", r#"/tool wire_money {"amount":5}"#);
    req.trust = Trust::Family;
    req.friend_id = Some("friend-Pia".into());
    let waits = d.run_turn(&req, &SyntheticModel).unwrap();
    let approval = waits.approval.unwrap();
    drop(d);

    let d = start();
    let answer = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    req.friend_id = None;
    let model = Recording(Mutex::new(Vec::new()));
    d.resume(&req, &answer, &model).unwrap();
    let seen = format!("{:?}", model.0.into_inner().unwrap()[0]);
    assert!(!seen.contains(SECRET) && !seen.contains(LIMIT), "{seen}");
    assert!(seen.contains("here you aren't shown"), "{seen}");
}

#[test]
fn an_approval_in_the_owners_terminal_hides_nothing_from_them() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let root = home.d.bundle().root().to_path_buf();
    drop(home.d);
    let start = || {
        let asks = crate::boot::Danger(Arc::default());
        let d = Daemon::open(&root).unwrap().with_tools(Box::new(asks));
        d.with_clock(home.clock.clone())
    };
    let sees = |d: &Daemon, chat: &str, goes_on: Option<&ApprovalAnswer>| {
        let mut req = TurnRequest::new(chat, "anything new?");
        req.trust = Trust::Family;
        let model = Recording(Mutex::new(Vec::new()));
        match goes_on {
            Some(answer) => d.resume(&req, answer, &model).unwrap(),
            None => d.run_turn(&req, &model).unwrap(),
        };
        let seen = format!("{:?}", model.0.into_inner().unwrap()[0]);
        seen.contains(SECRET) && seen.contains(LIMIT)
    };
    for (chat, restarts) in [("cli:main", false), ("cli:again", true)] {
        let mut d = start();
        let mut req = TurnRequest::new(chat, r#"/tool wire_money {"amount":5}"#);
        req.trust = Trust::Family;
        let waits = d.run_turn(&req, &SyntheticModel).unwrap();
        let approval = waits.approval.unwrap();
        if restarts {
            drop(d);
            d = start();
        }
        let answer = ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        sees(&d, chat, Some(&answer));
        home.clock.advance(1);
        assert!(sees(&d, chat, None), "restarts: {restarts}");
    }
}

#[test]
fn another_machine_that_does_not_say_who_reads_is_answered_as_for_a_stranger() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    for session in ["imessage:chat-pat", "scheduled:known-only-there"] {
        let session = format!("{session} on another machine");
        let input = json!({"session": "imessage:chat-Kit"});
        let seen = called(&home, &session, "owner", "peek_session", input);
        assert!(!seen.contains(SECRET), "{session}: {seen}");
    }
}

#[test]
fn a_friends_profile_leaves_out_what_was_learned_in_a_held_chat() {
    let home = home(|root, _| {
        let learned = |text: &str, chat: &str| {
            json!({"id": text, "about": {"person": "friend-Kit"}, "kind": "works_on",
                "text": text, "lastConfirmedAt": AT, "evidence": [{"room": chat, "at": AT}]})
        };
        let of_kit = "f633c1f169125edcad37b5f2e47a4023";
        impressions(
            root,
            of_kit,
            json!([
                learned("baking the sixtieth cake", "imessage:chat-Mum"),
                learned("baking for the market", "imessage:chat-Kit")
            ]),
        );
        json!([mums("imessage:chat-Mum")])
    });
    for (who, sees) in [("Kit", true), ("Pia", false)] {
        let seen = answer(&home, who, "look_up", json!({"query": "baking"}));
        assert!(seen.contains("market"), "{who}: {seen}");
        assert_eq!(seen.contains("sixtieth"), sees, "{who}: {seen}");
    }
}

/// `sealed` in agent.json, read anew by the next turn.
fn seal(home: &Home, sealed: &Value) {
    let file = home.d.bundle().root().join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    agent["sealed"] = sealed.clone();
    std::fs::write(file, agent.to_string()).unwrap();
}

/// What `who` gets in `session` from a turn and from each tool that reads other chats.
fn everything(home: &Home, session: &str, who: &str) -> Vec<(&'static str, String)> {
    let mut seen = vec![("the turn", home.sees(session, Some(who)))];
    for (tool, input) in [
        ("look_up", json!({"query": "ledger"})),
        ("desk_search", json!({"query": "ledger"})),
        ("peek_session", json!({})),
        ("list_scheduled_tasks", json!({})),
    ] {
        seen.push((tool, called(home, session, who, tool, input)));
    }
    seen
}

#[test]
fn nothing_from_a_sealed_place_is_shown_outside_it() {
    const CLIENTS: usize = 40;
    let ledger = |n: usize| format!("ledger{n:02}");
    let chat = |n: usize| format!("imessage:room{n:02}");
    // Kit works on the first two, and both are in Family.
    let who = |n: usize| if n < 2 { "Kit" } else { "Mum" };
    let home = home(|_, d| {
        let said = |n: usize| {
            let who = who(n);
            inbound(
                d,
                &ledger(n),
                &format!("room{n:02}"),
                &format!("{who}@example.com"),
                None,
                &format!("the {} is ready", ledger(n)),
            );
            let mut kept = limit(
                "friend-Pia",
                "friend-Kit",
                &format!("no {} talk", ledger(n)),
                None,
            );
            kept["id"] = json!(format!("i-{n}"));
            kept["evidence"] = json!([{"room": chat(n), "at": AT}]);
            kept["secret"] = json!(false);
            kept
        };
        (0..CLIENTS).map(said).collect()
    });
    for n in 0..CLIENTS {
        let key = format!("tool:send_message:{}:toolu_1:abcd", chat(n));
        let text = format!("{} is done", ledger(n));
        delivered(&home.d, &key, &format!("room{n:02}"), &text);
    }
    for n in 0..3 {
        let text = format!("{} adds up", ledger(n));
        called(
            &home,
            &chat(n),
            who(n),
            "desk_record_write",
            json!({"text": text}),
        );
        let task = json!({"title": format!("Check {}", ledger(n)), "prompt": "Check it",
            "run_at": "2026-12-21T09:00:00Z"});
        called(&home, &chat(n), who(n), "schedule_task", task);
    }

    // From a chat of its own, sealed below too, since what it is shown is then said there.
    for (from, seen) in everything(&home, "imessage:before", "Pia") {
        assert!(seen.contains("ledger"), "{from}: {seen}");
    }
    let mut sealed: serde_json::Map<_, _> = (0..CLIENTS)
        .map(|n| (format!("client{n:02}"), json!([chat(n)])))
        .collect();
    sealed.insert("before".into(), json!(["imessage:before"]));
    seal(&home, &json!(sealed));

    let none = |seen: &str, except: Option<usize>, place: &str| {
        for n in (0..CLIENTS).filter(|n| Some(*n) != except) {
            let ledger = ledger(n);
            let at = seen.find(&ledger);
            let around = at.map(|at| seen[..at].chars().rev().take(300).collect::<String>());
            let around = around.map(|text| text.chars().rev().collect::<String>());
            assert!(at.is_none(), "{ledger} in {place}: {around:?}");
        }
    };
    for (who, friend) in [("pat", "owner"), ("Kit", "Kit"), ("Pia", "Pia")] {
        for (from, seen) in everything(&home, &format!("imessage:chat-{who}"), friend) {
            none(&seen, None, &format!("{from}, {who}"));
        }
    }
    none(&home.sees("habit:heartbeat", None), None, "a habit");
    none(&home.sees("cli:main", Some("owner")), None, "the terminal");
    for n in 0..3 {
        let seen = everything(&home, &chat(n), who(n));
        for (from, seen) in &seen {
            none(seen, Some(n), &format!("{from}, {}", chat(n)));
        }
        let seen: String = seen.into_iter().map(|(_, seen)| seen).collect();
        assert!(seen.contains(&format!("{} adds up", ledger(n))), "{seen}");
        assert!(seen.contains(&format!("Check {}", ledger(n))), "{seen}");
    }
    for n in 3..CLIENTS {
        none(&home.sees(&chat(n), Some(who(n))), Some(n), &chat(n));
    }
    let board = home.d.peer_board().to_string();
    none(&board, None, "the board for other agents");
}

#[test]
fn nothing_goes_from_a_sealed_place_to_a_chat_outside_it() {
    let home = home(|_, _| json!([]));
    seal(
        &home,
        &json!({"bakery": ["imessage:chat-Kit", "imessage:chat-Mum"]}),
    );
    job_for(&home, "check-in", None);
    let sends = |to: &str| {
        let to = json!({"sense": "imessage", "conversation_id": to});
        let mut send = to.clone();
        send["text"] = json!("the harbour order");
        let mut job = json!({"job": "Ask", "done_when": "asked", "words": "ask them"});
        job["answer_to"] = to.clone();
        let mut later = json!({"title": "Ask", "prompt": "Ask", "in_minutes": 5});
        later["target_sense"] = to["sense"].clone();
        later["target_conversation_id"] = to["conversation_id"].clone();
        let session = format!("imessage:{}", to["conversation_id"].as_str().unwrap());
        let steer = json!({"session": session, "guidance": "order it"});
        [
            ("send_message", send),
            ("hand_off", job),
            ("schedule_task", later),
            ("steer_session", steer),
        ]
    };
    let tried = |who: &str, (tool, input): (&str, Value)| {
        let said = answer(&home, who, tool, input);
        (
            said.contains("sealed by your owner"),
            format!("{tool}: {said}"),
        )
    };
    for send in sends("chat-pat") {
        let (refused, said) = tried("Kit", send);
        assert!(refused, "{said}");
    }
    for send in sends("chat-Mum") {
        let (refused, said) = tried("Kit", send);
        assert!(!refused, "{said}");
    }
    // A job or a habit that isn't from the same place is outside it too.
    for to in ["scheduled:check-in", "habit:heartbeat"] {
        let steer = json!({"session": to, "guidance": "order it"});
        let (refused, said) = tried("Kit", ("steer_session", steer));
        assert!(refused, "{said}");
    }
    let (refused, said) = tried(
        "Kit",
        ("hand_off", json!({"id": "check-in", "say": "order it"})),
    );
    assert!(refused, "{said}");
    let ring = json!({"to": "+15550142", "opening": "Hi, the harbour order.", "purpose": "order"});
    let (refused, said) = tried("Kit", ("voice_call", ring));
    assert!(refused, "{said}");
    // Words may go in: only what is said there stays.
    for send in sends("chat-Kit") {
        let (refused, said) = tried("Pia", send);
        assert!(!refused, "{said}");
    }
}

const PICNIC: &str = "---\ntitle: Book the picnic boat\nstatus: active\n---\n\nThe picnic boat leaves \
                      from the east jetty.\n";

/// A card about the picnic, which `who` has the agent write in their own chat.
fn picnic(home: &Home, who: &str, friend: &str, (tool, field): (&str, &str)) {
    let path = "desk/home/picnic/task.md";
    let input = match field {
        "patch" => {
            let lines = PICNIC.lines().map(|line| format!("+{line}\n"));
            let lines: String = lines.collect();
            json!({"patch": format!("*** Begin Patch\n*** Add File: {path}\n{lines}*** End Patch\n")})
        }
        _ => json!({"path": path, "content": PICNIC}),
    };
    let session = format!("imessage:chat-{who}");
    other_cards(home);
    called(home, &session, friend, tool, input);
    let file = home.d.bundle().root().join(path);
    assert!(file.exists(), "{tool} wrote no card");
}

/// Whether `who` is shown the card when asking about the picnic.
fn sees_picnic(home: &Home, who: &str, friend: &str) -> bool {
    let session = format!("imessage:chat-{who}");
    let seen = home.told(&session, Some(friend), "how is the picnic boat coming on?");
    seen.contains("the east jetty")
}

/// Cards about other things: a turn is shown only the one that its words single out.
fn other_cards(home: &Home) {
    for (slug, title) in [
        ("roof", "Mend the roof"),
        ("bread", "Order rye bread"),
        ("vet", "Take the cat to the vet"),
    ] {
        let card = format!("---\ntitle: {title}\nstatus: active\n---\n\n{title} this week.\n");
        write(
            home.d.bundle().root(),
            &format!("desk/home/{slug}/task.md"),
            &card,
        );
    }
}

#[test]
fn a_card_is_not_shown_where_the_chat_it_was_written_from_is_not() {
    for tool in [("write_file", "content"), ("apply_patch", "patch")] {
        let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
        picnic(&home, "Mum", "Mum", tool);
        for (who, friend, sees) in [
            ("Pia", "Pia", false),
            ("Mum", "Mum", true),
            ("pat", "owner", true),
        ] {
            assert_eq!(sees_picnic(&home, who, friend), sees, "{tool:?} {who}");
        }
    }
}

#[test]
fn a_card_two_chats_wrote_is_held_when_either_is() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    for (who, friend) in [("Mum", "Mum"), ("pat", "owner")] {
        picnic(&home, who, friend, ("write_file", "content"));
    }
    assert!(!sees_picnic(&home, "Pia", "Pia"));
}

#[test]
fn a_card_the_desks_own_tools_write_keeps_its_chat() {
    for (tool, input) in [
        ("task_update", json!({"track": "home", "slug": "picnic"})),
        ("desk_save", json!({"paths": ["home/picnic/log.md"]})),
    ] {
        let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
        let root = home.d.bundle().root();
        write(root, "desk/home/picnic/task.md", PICNIC);
        other_cards(&home);
        assert!(sees_picnic(&home, "Pia", "Pia"));
        let call = ToolCall {
            id: "c1".into(),
            name: format!("mcp__desk__{tool}"),
            input,
        };
        let ctx = ToolContext {
            bundle_id: "test".into(),
            session_id: "imessage:chat-Mum".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        home.d.mcp_tools().execute(&call, &ctx);
        assert!(!sees_picnic(&home, "Pia", "Pia"), "{tool}");
    }
}

#[test]
fn a_card_that_takes_over_a_held_one_is_held_too() {
    for field in ["into_task", "to_slug"] {
        let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
        let root = home.d.bundle().root();
        write(root, "desk/home/picnic/task.md", PICNIC);
        other_cards(&home);
        let update = |who: &str, input| {
            let call = ToolCall {
                id: "c1".into(),
                name: "mcp__desk__task_update".into(),
                input,
            };
            let ctx = ToolContext {
                bundle_id: "test".into(),
                session_id: format!("imessage:chat-{who}"),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            };
            home.d.mcp_tools().execute(&call, &ctx);
        };
        update("Mum", json!({"slug": "boat"}));
        assert!(sees_picnic(&home, "Pia", "Pia"));
        update("pat", json!({"slug": "boat", field: "picnic"}));
        assert!(!sees_picnic(&home, "Pia", "Pia"), "{field}");
        assert!(sees_picnic(&home, "Mum", "Mum"), "{field}");
    }
}

#[test]
fn a_running_check_of_a_held_card_is_not_named_elsewhere() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    picnic(&home, "Mum", "Mum", ("write_file", "content"));
    let arc = home.d.arc_store().unwrap();
    let title = "Keep checking home/picnic".to_owned();
    let mut task = arc.wake_task(
        "check-abc-def".into(),
        title,
        "Look.".into(),
        "family",
        T1430,
    );
    task.one_shot = false;
    arc.create_local_task(&task, None).unwrap();
    home.told("scheduled:check-abc-def", None, "the harbour lamp");
    for (who, friend, sees) in [("Pia", "Pia", false), ("pat", "owner", true)] {
        let session = format!("imessage:chat-{who}");
        let listed = called(&home, &session, friend, "list_scheduled_tasks", json!({}));
        assert_eq!(listed.contains("home/picnic"), sees, "{who}: {listed}");
        let run = json!({"session": "scheduled:check-abc-def"});
        let read = called(&home, &session, friend, "peek_session", run);
        assert_eq!(read.contains("harbour lamp"), sees, "{who}: {read}");
    }
}

#[test]
fn the_owners_copy_of_their_chats_is_not_read_while_one_of_them_is_held() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    for input in [json!({"chat": "Mum"}), json!({})] {
        let read = answer(&home, "Pia", "read_chat", input);
        assert!(read.contains("isn't read for this chat"), "{read}");
    }
    for (who, friend) in [("Kit", "Kit"), ("pat", "owner")] {
        let session = format!("imessage:chat-{who}");
        let read = called(&home, &session, friend, "read_chat", json!({}));
        assert!(!read.contains("isn't read for this chat"), "{who}: {read}");
    }
}

#[test]
fn a_lesson_noted_in_a_held_chat_is_not_quoted_elsewhere() {
    let home = home(|_, _| json!([mums("imessage:chat-Mum")]));
    let tacit = "- Label every spare key with the door it opens.\n\
                 - Water the tomatoes before the sun reaches the roof.\n";
    write(home.d.bundle().root(), "psyche/TACIT.md", tacit);
    let noted = |who: &str, friend: &str, text: &str| {
        let session = format!("imessage:chat-{who}");
        let input = json!({"text": text});
        after(&home, &session, friend, "desk_record_write", &input).text()
    };
    noted(
        "Mum",
        "Mum",
        "Lesson: ask the harbour hall about candles for the sixtieth.",
    );
    for (who, friend, sees) in [("Pia", "Pia", false), ("pat", "owner", true)] {
        let seen = noted(
            who,
            friend,
            "Lesson: ask the harbour hall about candles early.",
        );
        assert_eq!(seen.contains("for the sixtieth"), sees, "{who}: {seen}");
    }
}

#[test]
fn a_card_from_a_sealed_place_is_shown_to_no_other_chat() {
    let home = home(|_, _| json!([]));
    picnic(&home, "Mum", "Mum", ("write_file", "content"));
    assert!(sees_picnic(&home, "pat", "owner"));
    seal(&home, &json!({"bakery": ["imessage:chat-Mum"]}));
    for (who, friend) in [("pat", "owner"), ("Kit", "Kit")] {
        assert!(!sees_picnic(&home, who, friend), "{who}");
    }
}

#[test]
fn words_nobody_can_place_are_shown_only_to_the_owner_and_say_so() {
    let home = home(|_, _| json!([]));
    write(
        home.d.bundle().root(),
        "desk/_record/diary/2026-12-19.md",
        "The quay gate sticks\n",
    );
    write(
        home.d.bundle().root(),
        "desk/home/quay/task.md",
        "---\ntitle: Mend the quay gate\nstatus: active\n---\n",
    );
    let quay = |who: &str, friend: &str| {
        let session = format!("imessage:chat-{who}");
        let query = json!({"query": "quay"});
        ["look_up", "desk_search"]
            .map(|tool| called(&home, &session, friend, tool, query.clone()))
            .concat()
            + &home.sees(&session, Some(friend))
    };
    let seen = quay("Kit", "Kit");
    assert!(seen.contains("gate sticks"), "{seen}");
    assert!(!seen.contains("sealed"), "{seen}");

    seal(&home, &json!({"bakery": ["imessage:chat-Mum"]}));
    let seen = quay("pat", "owner");
    assert!(seen.contains("gate sticks"), "{seen}");
    assert_eq!(seen.matches("\"place\"").count(), 2, "{seen}");
    for who in ["Kit", "Mum"] {
        let seen = quay(who, who);
        assert!(
            !seen.contains("quay gate") && !seen.contains("gate sticks"),
            "{seen}"
        );
    }
}

#[test]
fn a_tenant_or_a_whole_sense_can_be_sealed_and_a_setting_that_cannot_be_read_seals_every_chat() {
    let home = home(|_, _| json!([]));
    // Kit's chat is nearer named than its sense, so only the others share the place.
    for (sealed, sees) in [
        (json!({}), true),
        (json!({"all": ["imessage:"]}), true),
        (
            json!({"all": ["imessage:"], "kits": ["imessage:chat-Kit"]}),
            false,
        ),
        (json!({"works": ["tenant:t-1"]}), true),
        (json!("imessage:"), false),
    ] {
        seal(&home, &sealed);
        let input = json!({"session": "imessage:chat-Kit"});
        let seen = answer(&home, "Pia", "peek_session", input);
        assert_eq!(seen.contains(SECRET), sees, "{sealed}: {seen}");
    }
    let teams = |id: &str, tenant: Option<&str>| {
        let payload = json!({"sense_id": "teams", "params": {"conversation_id": id,
            "transport": "teams", "sender_external_id": "kit@example.com",
            "content_blocks": [{"kind": "text", "text": "the mooring fee went up"}],
            "transport_meta": {"is_group": false, "tenant_id": tenant}}});
        let key = format!("teams:{id}:1");
        let event = ouro_arc::InboundEvent {
            transport: "teams",
            idempotency_key: &key,
            payload: &payload,
        };
        let arc = home.d.arc_store().unwrap();
        arc.record_inbound(&event, T1430).unwrap();
    };
    teams("19:sealed", Some("T-1"));
    teams("19:open", Some("t-2"));
    teams("19:unsaid", None);
    seal(&home, &json!({"works": ["tenant:t-1"]}));
    let sees = |who: &str, friend: &str, chat: &str| {
        let input = json!({"session": format!("teams:{chat}")});
        let session = format!("imessage:chat-{who}");
        called(&home, &session, friend, "peek_session", input).contains("mooring")
    };
    for (who, friend, unsaid) in [("pat", "owner", true), ("Pia", "Pia", false)] {
        assert!(!sees(who, friend, "19:sealed"), "{who}");
        assert!(sees(who, friend, "19:open"), "{who}");
        // Nothing says which tenant it is in.
        assert_eq!(sees(who, friend, "19:unsaid"), unsaid, "{who}");
    }
}

/// What the harness starts for a chat is often saved with no place of its own.
#[test]
fn work_started_from_a_sealed_place_writes_only_there() {
    let home = home(|_, _| json!([]));
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    let arc = home.d.arc_store().unwrap();
    let made_by = |id: &str, by: Option<&str>| {
        let (title, prompt) = ("Look".into(), "Look at it.".into());
        let mut task = arc.wake_task(id.into(), title, prompt, "family", T1430);
        task.created_by_session = by.map(Into::into);
        arc.create_local_task(&task, None).unwrap();
    };
    made_by("for-kit", Some("imessage:chat-Kit"));
    made_by("for-that", Some("scheduled:for-kit"));
    made_by("for-nobody", None);
    made_by("for-itself", Some("scheduled:for-itself"));
    made_by("unanswered-1", None);
    made_by("task-unanswered-1", None);
    made_by("unanswered-2", Some("imessage:chat-Kit"));
    let ask = json!({"step": "Order flour", "why": "It ran out", "evidence": "The chat"});
    let request = ouro_arc::FamilyRequest {
        session: "imessage:chat-Kit".into(),
        trust: Trust::Friend,
        step: ask["step"].as_str().unwrap().into(),
        why: ask["why"].as_str().unwrap().into(),
        evidence: ask["evidence"].as_str().unwrap().into(),
        target_session: None,
        at_ms: T1430,
    };
    let review = arc.leave_family_request(&request).unwrap();
    let review = ouro_arc::family_review_task(&review);

    for (job, may_write_to) in [
        ("for-kit", ["chat-Kit"].as_slice()),
        ("for-that", &["chat-Kit"]),
        (&review, &["chat-Kit"]),
        ("for-nobody", &["chat-pat"]),
        ("for-itself", &["chat-pat"]),
        ("unanswered-1", &["chat-Kit", "chat-pat", "chat-Pia"]),
        ("task-unanswered-1", &["chat-Kit", "chat-pat", "chat-Pia"]),
        ("unanswered-2", &["chat-Kit"]),
    ] {
        for to in ["chat-Kit", "chat-pat", "chat-Pia"] {
            let send = json!({"sense": "imessage", "conversation_id": to, "text": "flour"});
            let session = format!("scheduled:{job}");
            let said = called(&home, &session, "owner", "send_message", send);
            let refused = said.contains("sealed by your owner");
            assert_eq!(
                refused,
                !may_write_to.contains(&to),
                "{job} to {to}: {said}"
            );
        }
    }
}

#[test]
fn a_request_left_in_a_sealed_chat_is_read_and_settled_only_there() {
    let home = home(|_, _| json!([]));
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    let arc = home.d.arc_store().unwrap();
    let left = |session: &str| {
        let request = ouro_arc::FamilyRequest {
            session: session.into(),
            trust: Trust::Friend,
            step: format!("Order flour for {session}"),
            why: "It ran out".into(),
            evidence: "The chat".into(),
            target_session: None,
            at_ms: T1430,
        };
        arc.leave_family_request(&request).unwrap()
    };
    let (kits, pias) = (left("imessage:chat-Kit"), left("imessage:chat-Pia"));
    for (who, friend, reads) in [("pat", "owner", false), ("Kit", "Kit", true)] {
        let session = format!("imessage:chat-{who}");
        let ask = |input: Value| called(&home, &session, friend, "family_request", input);
        let listed = ask(json!({}));
        assert!(listed.contains(&pias), "{listed}");
        assert_eq!(listed.contains(&kits), reads, "{listed}");
        assert_eq!(listed.contains("held_back"), !reads, "{listed}");
        let board = home.sees(&session, Some(friend));
        assert_eq!(board.contains("2 lower-trust requests"), reads, "{board}");
        assert_eq!(ask(json!({"id": kits})).contains("flour"), reads, "{who}");
        if !reads {
            ask(json!({"id": kits, "status": "done"}));
            assert_eq!(arc.pending_family_requests().unwrap().len(), 2);
        }
    }
}

#[test]
fn a_problem_reported_in_a_sealed_chat_is_not_made_public_or_named_elsewhere() {
    let home = home(|_, _| json!([]));
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    let report = json!({"component": "send", "severity": "high", "symptom": "flour order was lost",
        "public_title": "An order was lost", "public_body": "It was lost."});
    let said = answer(&home, "Kit", "report_friction", report);
    assert!(said.contains("sealed by your owner"), "{said}");
    assert!(said.contains("not_filed"), "{said}");
    for (who, sees) in [("Kit", true), ("Pia", false)] {
        let seen = home.chat(who);
        assert_eq!(seen.contains("problem report"), sees, "{who}: {seen}");
    }
}

#[test]
fn a_problem_first_and_last_reported_elsewhere_still_keeps_a_sealed_chats_part() {
    let home = home(|_, _| json!([]));
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    for who in ["Pia", "Kit", "Pia"] {
        let report = json!({"component": "send", "severity": "high", "symptom": "an order was lost",
            "evidence": format!("seen with {who}")});
        answer(&home, who, "report_friction", report);
    }
    for (who, sees) in [("Kit", true), ("Pia", false)] {
        let seen = home.chat(who);
        assert_eq!(seen.contains("problem report"), sees, "{who}: {seen}");
    }
}

#[test]
fn a_habit_made_by_work_for_a_sealed_chat_stays_there_and_no_other_is_changed_from_it() {
    let home = home(|_, _| json!([]));
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    let arc = home.d.arc_store().unwrap();
    for (id, by) in [("for-kit", Some("imessage:chat-Kit")), ("for-nobody", None)] {
        let mut task = arc.wake_task(
            id.into(),
            "Look".into(),
            "Look at it.".into(),
            "family",
            T1430,
        );
        task.created_by_session = by.map(Into::into);
        arc.create_local_task(&task, None).unwrap();
    }
    let root = home.d.bundle().root().to_owned();
    std::fs::create_dir_all(root.join("habits")).unwrap();
    let habit = |words: &str| format!("---\ntitle: Flour\ncadence: 1d\n---\n{words}\n");
    std::fs::write(root.join("habits/own.md"), habit("Look at the flour.")).unwrap();

    let pause = |id: &str| {
        json!({"id": id, "status": "paused", "pause_reason": "Kit is short of rye.",
            "pause_until": "2027-06-01T12:00:00Z"})
    };

    for (job, name) in [("for-kit", "kits"), ("for-nobody", "nobodys")] {
        let session = format!("scheduled:{job}");
        let write = json!({"path": format!("habits/{name}.md"), "content": habit("Order flour.")});
        let said = called(&home, &session, "owner", "write_file", write);
        assert!(!said.contains("sealed by your owner"), "{job}: {said}");
        for (tool, input) in [
            (
                "edit_file",
                json!({"path": "habits/own.md", "old": "flour", "new": "rye"}),
            ),
            (
                "append_file",
                json!({"path": "habits/own.md", "content": "Kit is short of rye."}),
            ),
            (
                "write_file",
                json!({"path": "habits/own.md", "content": habit("Kit needs rye.")}),
            ),
            ("tune_habit", pause("own")),
        ] {
            let said = called(&home, &session, "owner", tool, input);
            assert!(
                said.contains("sealed by your owner"),
                "{job} {tool}: {said}"
            );
        }
    }
    // Its own it may change.
    let change = json!({"path": "habits/kits.md", "old": "flour", "new": "rye flour"});
    let said = answer(&home, "Kit", "edit_file", change);
    assert!(said.contains("replaced 1"), "{said}");

    // One sent in parts has nothing to say whose it is until its header is closed.
    for (tool, part) in [
        ("write_file", "---\ntitle: Rye\n"),
        ("append_file", "cadence: 1d\n---\nOrder rye.\n"),
    ] {
        let part = json!({"path": "habits/parts.md", "content": part});
        let said = answer(&home, "Kit", tool, part);
        assert!(!said.contains("sealed by your owner"), "{tool}: {said}");
    }

    ouro_arc::sync_bundle_habits_dir(&root, &arc).unwrap();
    for (name, may_write_to) in [
        ("parts", ["chat-Kit"].as_slice()),
        ("kits", &["chat-Kit"]),
        ("nobodys", &["chat-pat"]),
        ("own", &["chat-Kit", "chat-pat", "chat-Pia"]),
    ] {
        for to in ["chat-Kit", "chat-pat", "chat-Pia"] {
            let send = json!({"sense": "imessage", "conversation_id": to, "text": "flour"});
            let session = format!("habit:{name}");
            let said = called(&home, &session, "owner", "send_message", send);
            let refused = said.contains("sealed by your owner");
            assert_eq!(
                refused,
                !may_write_to.contains(&to),
                "{name} to {to}: {said}"
            );
        }
    }
}

#[test]
fn a_folder_open_to_a_sealed_chat_is_not_named_elsewhere() {
    let home = home(|_, _| json!([]));
    let folder = home.d.bundle().root().join("recipes");
    std::fs::create_dir_all(&folder).unwrap();
    let opened = answer(&home, "Kit", "open_folder", json!({"folder": "recipes"}));
    assert!(opened.contains("recipes"), "{opened}");
    let listed = || {
        let pats = "imessage:chat-pat";
        called(&home, pats, "owner", "open_folder", json!({}))
    };
    let seen = listed();
    assert!(seen.contains("`recipes` to"), "{seen}");
    seal(&home, &json!({"bakery": ["imessage:chat-Kit"]}));
    let seen = listed();
    assert!(!seen.contains("`recipes` to"), "{seen}");
    assert!(seen.contains("kept from this one"), "{seen}");
}
