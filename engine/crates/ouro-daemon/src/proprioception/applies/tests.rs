#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::providers::LaneExecutorRegistry;
use crate::{Daemon, TurnRequest};
use ouro_arc::InboundEvent;
use ouro_core::{
    Effect, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_sense_host::identity::GroupChat;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

const NOON: u64 = 1_798_372_800_000; // 2026-12-27T12:00:00Z
const UTC: &str = "this calendar's times are in UTC";
const BOOK: &str = "mcp__calendar__book";

/// Plays the turn's scripted replies, and answers each pick with `pick`.
struct Model {
    replies: Mutex<VecDeque<Vec<ModelEvent>>>,
    pick: &'static str,
    turns: Mutex<Vec<String>>,
    picks: Mutex<Vec<String>>,
}

impl ModelExecutor for Model {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let sent = serde_json::to_string(&req.messages).unwrap();
        let events = if sent.contains("<lines>") {
            self.picks.lock().unwrap().push(sent);
            vec![ModelEvent::TextDelta(self.pick.into())]
        } else {
            self.turns.lock().unwrap().push(sent);
            let next = self.replies.lock().unwrap().pop_front();
            next.unwrap_or_else(|| vec![ModelEvent::TextDelta("Done.".into())])
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// A calendar that keeps its bookings, and a shop.
#[derive(Default)]
struct Calendar(Mutex<Vec<Value>>);

impl ToolExecutor for Calendar {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(BOOK, "Books a time.", json!({"type":"object"}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("mcp__shop__open", "Opens a shop.", json!({"type":"object"})),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        if call.name == BOOK {
            self.0.lock().unwrap().push(call.input.clone());
            return ToolOutcome::ok("booked");
        }
        ToolOutcome::ok("Welcome to Larkspur. Sign in to go on.")
    }
}

fn call(id: &str, name: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Block(ContentBlock::tool_use(id, name, input)),
        ModelEvent::Stop(StopReason::ToolUse),
    ]
}

struct Pip {
    _dir: tempfile::TempDir,
    daemon: Daemon,
    model: Arc<Model>,
    calendar: Arc<Calendar>,
    turns: AtomicUsize,
}

impl Pip {
    fn new(pick: &'static str, replies: Vec<Vec<ModelEvent>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pip.ouro");
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::create_dir_all(root.join("state/lessons")).unwrap();
        let agent = json!({
            "version": 2, "name": "pip",
            "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
            "agentFacing": {"provider": "synthetic", "model": "synthetic-1"}
        });
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        for name in ["Nora", "Kit"] {
            let id = name.to_lowercase();
            let friend = json!({"id":id,"name":name,"kind":"human","trustLevel":"family",
                "externalIds":[{"provider":"imessage","externalId":format!("{id}@example.test")}]});
            std::fs::write(root.join(format!("friends/{id}.json")), friend.to_string()).unwrap();
        }
        let calendar = Arc::new(Calendar::default());
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(NOON)))
            .with_extra_tools(Arc::clone(&calendar) as _);
        let model = Arc::new(Model {
            replies: Mutex::new(replies.into()),
            pick,
            turns: Mutex::default(),
            picks: Mutex::default(),
        });
        daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(&model) as _));
        Self {
            _dir: dir,
            daemon,
            model,
            calendar,
            turns: AtomicUsize::new(0),
        }
    }

    /// Something `who` said in a chat of their own, a day ago. `scope` changes how it was saved.
    fn said(&self, id: &str, who: &str, about: &str, said: &str, scope: Value) {
        let mut kept = json!({
            "about":about,"kind":"correction","said":said,"did":"Booked it an hour late",
            "at_ms":NOON - 86_400_000,"readers":[who],"lasts":"always","until_ms":null,
            "applies":{"person":[who],"job":[],"tool":[],"words":[]}
        });
        for (key, value) in scope.as_object().unwrap() {
            if kept.get(key).is_some() {
                kept[key] = value.clone();
            } else {
                kept["applies"][key] = value.clone();
            }
        }
        let lessons = self.daemon.bundle().root().join("state/lessons");
        std::fs::write(lessons.join(format!("{id}.json")), kept.to_string()).unwrap();
    }

    /// A message in `chat`, where `named` read along, of the `people` who do.
    fn wrote(&self, chat: &str, named: &[&str], people: usize) {
        let handles: Vec<_> = named
            .iter()
            .map(|id| format!("{id}@example.test"))
            .collect();
        let payload = json!({"params":{"transport":"imessage","conversation_id":chat,
            "transport_meta":{"is_group":people > 1,"participants":handles,"participant_count":people}}});
        let event = InboundEvent {
            idempotency_key: &format!("imessage:imessage:{chat}"),
            transport: "imessage",
            payload: &payload,
        };
        let arc = self.daemon.arc_store().unwrap();
        arc.record_inbound(&event, NOON).unwrap();
    }

    /// Runs a turn of `who`'s and gives what the model was sent at each of its steps.
    fn turn(&self, who: &str, message: &str, change: impl Fn(&mut TurnRequest)) -> Vec<String> {
        let mut req = TurnRequest::new(&format!("imessage:{who}"), message);
        req.trust = Trust::Family;
        let key = self.turns.fetch_add(1, Ordering::SeqCst);
        req.inbound_key = Some(format!("message-{key}"));
        req.transport = Some("imessage".into());
        req.friend_id = Some(who.into());
        req.sender_name = Some(who.into());
        change(&mut req);
        let model: Arc<dyn ModelExecutor> = Arc::clone(&self.model) as _;
        let report = self.daemon.run_turn_arc(&req, model).unwrap();
        assert_eq!(report.status, "completed", "{}", report.text);
        std::mem::take(&mut *self.model.turns.lock().unwrap())
    }

    /// What the model was given to pick from since this was last asked.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.model.picks.lock().unwrap())
    }
}

/// A turn with the tools that do the work, which a chat leaves to a job.
fn at_the_desk(req: &mut TurnRequest) {
    req.session = "cli:kit".into();
    req.transport = None;
}

#[test]
fn a_lesson_about_a_tool_shows_when_the_tool_is_used_and_not_before() {
    let at = |t: &str| json!({ "at": t });
    let pip = Pip::new(
        r#"{"picks":[]}"#,
        vec![call("1", BOOK, at("15:00")), call("2", BOOK, at("14:00"))],
    );
    let scope = json!({"tool":["calendar"]});
    pip.said("aaaaaaaaaaaaaaaa", "kit", "Calendar times", UTC, scope);
    let steps = pip.turn("kit", "Book me in at three.", at_the_desk);
    assert_eq!(steps.len(), 3);
    assert!(!steps[0].contains(UTC), "{}", steps[0]);
    // It's told that there is something, so that it makes the call instead of asking Kit.
    let named = format!("before about using `{BOOK}`");
    assert!(steps[0].contains(&named), "{}", steps[0]);
    assert!(
        steps[1].contains(UTC) && steps[1].contains("did not run yet"),
        "{}",
        steps[1]
    );
    // The first call waited for the words, and the second isn't held again.
    assert_eq!(*pip.calendar.0.lock().unwrap(), [at("14:00")]);
    assert_eq!(steps[2].matches(UTC).count(), 1);
    assert!(pip.asked().is_empty());

    // It is still in the chat, so the next turn's call runs at once.
    let again = call("3", BOOK, at("09:00"));
    pip.model.replies.lock().unwrap().push_back(again);
    let steps = pip.turn("kit", "And at ten tomorrow.", at_the_desk);
    assert_eq!(steps.last().unwrap().matches(UTC).count(), 1);
    assert_eq!(pip.calendar.0.lock().unwrap().len(), 2);
}

#[test]
fn a_tool_is_named_only_to_who_spoke_of_it_and_for_all_its_uses() {
    let pip = Pip::new(r#"{"picks":[]}"#, Vec::new());
    let opens = || pip.turn("kit", "Hi.", at_the_desk).remove(0);
    let scope = |words: Value| json!({"tool":["calendar"],"words":words});
    pip.said("a1", "nora", "Calendar", UTC, scope(json!([])));
    pip.said("a2", "kit", "Dentist", UTC, scope(json!(["dentist"])));
    assert!(!opens().contains("before about using"));
    pip.said("a3", "kit", "Calendar", UTC, scope(json!([])));
    assert!(opens().contains("before about using"));
}

#[test]
fn a_lesson_for_some_uses_of_a_tool_can_still_be_picked_as_the_turn_opens() {
    let pip = Pip::new(r#"{"picks":[0]}"#, Vec::new());
    let some = json!({"tool":["calendar"],"words":["dentist"]});
    pip.said("a1", "kit", "Calendar times", UTC, some);
    let opens = pip
        .turn("kit", "Book the vet at three.", at_the_desk)
        .remove(0);
    assert!(opens.contains(UTC), "{opens}");
}

#[test]
fn whoever_is_shown_what_was_saved_has_it_asked_with_their_message() {
    let pip = Pip::new(r#"{"picks":[]}"#, Vec::new());
    for trust in Trust::ALL {
        let steps = pip.turn("kit", "Hi.", |req| {
            req.session = format!("imessage:{trust:?}");
            req.trust = trust;
            req.reply_to = Some(ouro_sense_host::runner::ReplyTo {
                sense: "imessage".into(),
                conversation_id: "kit".into(),
                message_id: Some("m1".into()),
                in_reply_to: None,
            });
        });
        let asked = steps[0].contains(crate::REMARK);
        assert_eq!(asked, !trust.is_guest(), "{trust:?}");
    }
}

#[test]
fn a_lesson_about_one_person_is_not_shown_to_another() {
    let pip = Pip::new(r#"{"ahead":["lunch"],"picks":[0]}"#, Vec::new());
    let words = "never order me fish";
    pip.said("bbbbbbbbbbbbbbbb", "nora", "Lunch", words, json!({}));
    assert!(!pip.turn("kit", "Order lunch.", |_| {})[0].contains(words));
    assert!(pip.asked().is_empty());

    // Nor to Nora where Kit reads along, or where the list of who does isn't whole.
    for (chat, people) in [("lunch", 2), ("team", 3)] {
        pip.wrote(chat, &["nora", "kit"], people);
        let steps = pip.turn("nora", "Order lunch.", |req| {
            req.session = format!("imessage:{chat}");
            req.group = Some(GroupChat::default());
        });
        assert!(!steps[0].contains(words));
    }
    assert!(pip.asked().is_empty());

    let steps = pip.turn("nora", "Order lunch.", |_| {});
    assert!(steps[0].contains(words), "{}", steps[0]);
    assert!(steps[0].contains("Nora corrected you"), "{}", steps[0]);
    assert_eq!(pip.asked().len(), 1);
}

#[test]
fn nothing_that_applies_adds_nothing() {
    let pip = Pip::new(r#"{"picks":[]}"#, Vec::new());
    let plain = || !pip.turn("kit", "Hi.", |_| {})[0].contains("Said to you before");
    assert!(plain());
    // What was for one occasion, what has run out and what can't be read.
    let over = json!({"lasts":"until","until_ms":NOON});
    pip.said("c1", "kit", "Lunch", "not today", json!({"lasts":"once"}));
    pip.said("c2", "kit", "Lunch", "not this week", over);
    let broken = pip.daemon.bundle().root().join("state/lessons/c3.json");
    std::fs::write(broken, "{").unwrap();
    assert!(plain());
    assert!(pip.asked().is_empty());
    pip.said("c4", "kit", "Lunch", "never fish", json!({}));
    assert!(plain());
    assert_eq!(pip.asked().len(), 1);
}

#[test]
fn what_there_was_no_room_for_is_said() {
    let pip = Pip::new(r#"{"picks":[0,1,2,3,4,5,6,7]}"#, Vec::new());
    for n in 0..300 {
        let said = format!("remark {n}. {}", "x".repeat(500));
        let at = json!({"at_ms": NOON - 1000 + n});
        pip.said(&format!("{n:016}"), "kit", "Lunch", &said, at);
    }
    let opens = pip.turn("kit", "Order lunch.", |_| {}).remove(0);
    assert_eq!(opens.matches("Their words").count(), 6, "{opens}");
    assert!(opens.contains("2 more may matter too"), "{opens}");
    assert_eq!(opens.matches(TOO_MANY).count(), 1, "{opens}");
    let asked = pip.asked().remove(0);
    assert!(asked.contains(TOO_MANY) && asked.contains("remark 299."));
    assert!(!asked.contains("remark 0."));
    // The agent can still see it, so it isn't said again.
    let next = pip.turn("kit", "And a drink.", |_| {}).remove(0);
    assert_eq!(next.matches(TOO_MANY).count(), 1, "{next}");

    assert_eq!(window("one larkspur two", 4), "one larkspur two");
    let long = format!("{}larkspur{}", "a".repeat(400), "b".repeat(400));
    let around = window(&long, 400);
    assert!(around.starts_with("…a") && around.ends_with("b…"));
}

#[test]
fn a_phone_call_does_not_wait_for_a_pick() {
    let pip = Pip::new(r#"{"picks":[0]}"#, Vec::new());
    pip.said("dddddddddddddddd", "kit", "Lunch", "never fish", json!({}));
    pip.turn("kit", "Order lunch.", |req| {
        req.session = "voice:kit".into();
        req.transport = Some("voice".into());
    });
    assert!(pip.asked().is_empty());
}

#[test]
fn a_name_that_turns_up_in_a_step_is_picked_from_once() {
    let pip = Pip::new(r#"{"picks":[0]}"#, Vec::new());
    let words = json!({"words":["larkspur"]});
    pip.said("eeeeeeeeeeeeeeee", "kit", "Shops", "use my address", words);
    let sink = pip.daemon.telemetry_sink();
    let applies = Applies::new(
        pip.daemon.bundle().root().to_path_buf(),
        Audience::one("kit").unwrap(),
        "s",
        Arc::default(),
        Arc::new(ManualClock::new(NOON)),
        Arc::clone(&sink),
    );
    let lanes = LaneExecutorRegistry::new(Arc::clone(&pip.model) as _);
    let sampler = crate::sampling::LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "m");
    let reader = MemoryReader::new(Arc::new(sampler), sink);
    let after = |said: &str| {
        let used = ContentBlock::tool_use("1", "look", json!({}));
        let got = ContentBlock::tool_result("1", said, false);
        let step = [Message::assistant(vec![used]), Message::user(vec![got])];
        applies.after_step(&reader, &step, &[], &CancelToken::new())
    };
    assert_eq!(after("the larkspurs are out"), None);
    assert!(pip.asked().is_empty());
    let told = after("Welcome to Larkspur!").unwrap();
    assert!(told.contains("use my address"), "{told}");
    assert_eq!(after("Larkspur again"), None);
    assert_eq!(pip.asked().len(), 1);
}

#[test]
fn a_word_that_starts_a_line_of_a_call_turns_up() {
    let pip = Pip::new(r#"{"picks":[]}"#, Vec::new());
    let scope = json!({"tool":["shell"],"words":["git push"]});
    pip.said("a1", "kit", "Pushing", "ask me first", scope);
    let applies = Applies::new(
        pip.daemon.bundle().root().to_path_buf(),
        Audience::one("kit").unwrap(),
        "s",
        Arc::default(),
        Arc::new(ManualClock::new(NOON)),
        pip.daemon.telemetry_sink(),
    );
    let before = |command: &str| {
        let call = ToolCall {
            id: "1".into(),
            name: "shell".into(),
            input: json!({"command": command}),
        };
        applies.before(&call, &[])
    };
    assert!(before("cd /repo\ngit push").is_some());
    assert_eq!(before("cd /repo\ngit pushed"), None);
}

#[test]
fn a_run_is_shown_only_what_the_chat_it_was_asked_for_in_may_see() {
    let pip = Pip::new(r#"{"picks":[0,1,2]}"#, Vec::new());
    pip.said("f1", "nora", "Lunch", "never order me fish", json!({}));
    pip.said("f2", "kit", "Lunch", "order me fish", json!({}));
    let both = json!({"readers":["kit","nora"]});
    pip.said("f3", "kit", "Lunch", "we eat at noon", both);
    pip.wrote("kit", &["kit"], 1);
    pip.wrote("lunch", &["nora", "kit"], 2);
    pip.wrote("team", &["nora", "kit"], 3);
    let asked = |by: &str, chat: &str| {
        let (by, chat) = (by.into(), format!("imessage:{chat}"));
        json!({"origin": HabitOrigin::Requested { by, chat, at_ms: 1 }})
    };
    let arc = pip.daemon.arc_store().unwrap();
    for (n, (job, shown)) in [
        (asked("kit", "kit"), [false, true, true]),
        (asked("Kit (friend_id: kit)", "kit"), [false, true, true]),
        (asked("kit", "lunch"), [false, false, true]),
        (asked("kit", "team"), [false; 3]),
        (asked("kit", "somewhere"), [false; 3]),
        (json!({}), [false; 3]),
        (json!({"origin": HabitOrigin::SelfMade}), [false; 3]),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("handoff-{n}");
        arc.put_record("hand_offs", &id, &job).unwrap();
        let steps = pip.turn("kit", "Order lunch.", |req| {
            req.session = format!("scheduled:{id}");
            req.transport = Some("scheduler".into());
            (req.friend_id, req.sender_name) = (None, None);
        });
        let words = ["never order me fish", "“order me fish", "we eat at noon"];
        assert_eq!(words.map(|w| steps[0].contains(w)), shown, "{job}");
    }
    // Nor is one that reports to a chat it wasn't asked for in.
    for (n, (to, shown)) in [("kit", true), ("nora", false)].into_iter().enumerate() {
        let id = format!("lunch-{n}");
        let task = json!({"id": id, "target_sense": "imessage", "target_conversation_id": to});
        arc.put_record("scheduled_tasks", &id, &task).unwrap();
        let source = json!({"place": {"chat": "imessage:kit"}, "said_by": "kit"});
        arc.put_record(
            "record_sources",
            &format!("15-scheduled_tasks/{id}"),
            &source,
        )
        .unwrap();
        let steps = pip.turn("kit", "Order lunch.", |req| {
            req.session = format!("scheduled:{id}");
            req.transport = Some("scheduler".into());
            (req.friend_id, req.sender_name) = (None, None);
        });
        assert_eq!(steps[0].contains("we eat at noon"), shown, "{to}");
    }
    // A habit whose maker nobody noted is shown nothing, and the heartbeat is the agent's own.
    let root = pip.daemon.bundle().root();
    let habit = |id| Audience::of_habit(&arc, root, true, id, None);
    assert!(habit("lunch").is_none() && matches!(habit("heartbeat"), Some(Audience::Own)));
}

#[test]
fn only_numbers_of_lines_are_picks() {
    let read = |answer| picks(answer, 3);
    assert_eq!(
        read(r#"{"ahead":["a"],"picks":[2,2,9,0]} ok"#),
        Some(vec![2, 0])
    );
    assert_eq!(read(r#"{"picks":[]}"#), Some(vec![]));
    assert_eq!(read(r#"{"picks":[9]}"#), None);
    assert_eq!(read("none"), None);
}
