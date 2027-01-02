//! A question in a burst, or an ask in passing, is caught by a second look at what somebody wrote,
//! in a turn that follows the answer (ouroboros#4111).

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, say,
};
use ouro_core::waiting::LOOK_AGAIN;
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelExecutor, ModelRequest, ModelStream, Role,
};
use ouro_daemon::Daemon;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

struct World {
    teams: Option<TeamsSense>,
    daemon: Arc<Daemon>,
    model: Arc<ScriptedModel>,
    _dir: tempfile::TempDir,
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(teams) = self.teams.take() {
            teams.close(&self.daemon);
        }
    }
}

/// What the newest turn of `request` opened with.
fn newest(request: &ModelRequest) -> String {
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    let mut asked = request.messages.iter().rev();
    asked
        .find(|m| m.role == Role::User && !m.content.iter().any(result))
        .map(Message::text)
        .unwrap_or_default()
}

/// Nora, a friend, in a chat whose answers `answer` gives and whose second looks `look` takes.
fn world(
    answer: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
    look: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
) -> World {
    world_at("friend", answer, look)
}

fn world_at(
    trust: &str,
    answer: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
    look: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
) -> World {
    world_on(trust, answer, look, |model| model)
}

/// As [`world_at`], in chats that `chat` makes of the model.
fn world_on(
    trust: &str,
    answer: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
    look: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
    chat: impl FnOnce(Arc<ScriptedModel>) -> Arc<dyn ModelExecutor>,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "handy", json!({}));
    std::fs::create_dir_all(root.join("friends")).unwrap();
    let nora = json!({
        "id": "friend-nora", "name": "Nora", "kind": "human", "trustLevel": trust,
        "externalIds": [{"provider": "teams", "externalId": "nora-ext"}],
    });
    std::fs::write(root.join("friends/friend-nora.json"), nora.to_string()).unwrap();
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = ScriptedModel::new(
        move |_, request| match newest(request).contains(LOOK_AGAIN) {
            true => look(request),
            false => answer(request),
        },
    );
    let chat = chat(Arc::clone(&model));
    let teams = Some(TeamsSense::connect_with(&daemon, &root, chat));
    World {
        teams,
        daemon,
        model,
        _dir: dir,
    }
}

fn called(request: &ModelRequest, tool: &str) -> usize {
    let blocks = request.messages.iter().flat_map(|m| &m.content);
    blocks
        .filter(|b| matches!(b, ContentBlock::ToolUse { name, .. } if name == tool))
        .count()
}

fn rest() -> Reply {
    Ok(call("r", "rest", json!({"reason": "nothing is missing"})))
}

fn save(id: &str) -> Reply {
    let task = json!({
        "title": "Plumber", "prompt": "Nora asked: remind me to call the plumber.",
        "in_minutes": 60, "target_sense": "teams", "target_conversation_id": "conv-nora",
    });
    Ok(call(id, "schedule_task", task))
}

impl World {
    fn writes(&self, id: &str, text: &str) {
        self.teams.as_ref().unwrap().nora_writes(id, text);
    }

    fn sent(&self) -> Vec<String> {
        let sent = self.teams.as_ref().unwrap().sent();
        sent.into_iter().map(|p| p.text).collect()
    }

    /// What each second look read.
    fn looks(&self) -> Vec<String> {
        let texts = self.model.requests().iter().map(newest).collect::<Vec<_>>();
        let mut looks: Vec<_> = texts
            .into_iter()
            .filter_map(|t| Some(t[t.find(LOOK_AGAIN)?..].to_string()))
            .collect();
        looks.dedup();
        looks
    }

    fn saved(&self) -> usize {
        let arc = self.daemon.arc_store().unwrap();
        arc.list_scheduled_tasks()
            .unwrap()
            .iter()
            .filter(|t| t.title == "Plumber")
            .count()
    }
}

#[test]
fn two_questions_in_a_burst_both_get_answers() {
    let w = world(|_| Ok(say("The van is back.")), |_| Ok(say("Milk too.")));
    w.writes("m1", "is the van back?\nand did we get milk?");
    assert_eq!(w.sent(), ["The van is back.", "Milk too."]);
    let looks = w.looks();
    assert_eq!(looks.len(), 1, "{looks:#?}");
    assert!(
        looks[0].contains("Nora wrote:\n- \"is the van back? and did we get milk?\"\n"),
        "{}",
        looks[0]
    );
    // The look quotes questions that were answered. It is no question of its own.
    let requests = w.model.requests();
    let look = requests.iter().map(newest).find(|t| t.contains(LOOK_AGAIN));
    assert!(!look.unwrap().contains("still owed"));
    // The next look is at what came after it only.
    w.writes("m2", "great");
    let looks = w.looks();
    assert_eq!(looks.len(), 2);
    assert!(
        looks[1].contains("- \"great\"") && !looks[1].contains("van"),
        "{}",
        looks[1]
    );
}

#[test]
fn a_thing_already_saved_is_not_saved_twice() {
    let w = world(
        |r| match called(r, "schedule_task") {
            0 => save("s1"),
            _ => Ok(say("Saved.")),
        },
        // The look sees the call its turn made, so it has nothing to do.
        |r| match called(r, "schedule_task") {
            0 => save("s2"),
            _ => rest(),
        },
    );
    w.writes("m1", "morning! remind me to call the plumber");
    assert_eq!((w.saved(), w.looks().len()), (1, 1));
    assert_eq!(w.sent(), ["Saved."]);
}

#[test]
fn an_ask_in_passing_is_saved_after_the_answer() {
    let w = world(
        |_| Ok(say("Morning!")),
        |r| match called(r, "schedule_task") {
            0 => save("s1"),
            _ => rest(),
        },
    );
    w.writes("m1", "morning! remind me to call the plumber");
    assert_eq!((w.saved(), w.sent()), (1, vec!["Morning!".to_string()]));
}

#[test]
fn thinking_aloud_saves_nothing() {
    let w = world(|_| Ok(say("Could be fun.")), |_| rest());
    w.writes("m1", "maybe I'll repaint the shed one day");
    assert_eq!((w.saved(), w.looks().len()), (0, 1));
    assert!(w.looks()[0].contains("Thinking aloud, jokes, news"));
    assert_eq!(w.sent(), ["Could be fun."]);
    // The owner's list of chats still shows the last thing said.
    let chats = w.daemon.conversation_summaries(1).unwrap().sessions;
    assert_eq!(chats[0].last_role, Some(Role::Assistant));
    assert_eq!(chats[0].last_preview, "Could be fun.");
}

#[test]
fn a_bare_yes_belongs_to_the_question_it_was_written_under() {
    let w = world(|_| Ok(say("On it.")), |_| rest());
    let asked = json!({"message_id": "q1", "text": "Shall I book Marek?", "from_me": true});
    let teams = w.teams.as_ref().unwrap();
    teams.nora_sends_with("yes", json!({"message_id": "m1", "reply_to": asked}));
    teams.idle();
    let looks = w.looks();
    assert_eq!(looks.len(), 1, "{looks:#?}");
    assert!(looks[0].contains("wrote:\n- \"yes\"\n"), "{}", looks[0]);
    assert!(looks[0].contains("A bare yes or no answers only what it was written under"));
    // What it was written under is above the look, where the agent reads both.
    let requests = w.model.requests();
    let above = requests.last().unwrap().messages.iter().map(Message::text);
    let above = above.collect::<Vec<_>>().join("\n");
    let question = above.find("Shall I book Marek?");
    assert!(
        question.is_some() && question < above.find(LOOK_AGAIN),
        "{above}"
    );
}

#[test]
fn a_failed_check_changes_nothing() {
    let w = world(
        |_| Ok(say("Morning!")),
        |_| Err(ModelError::Invalid("made up".into())),
    );
    w.writes("m1", "morning!");
    assert_eq!((w.saved(), w.looks().len()), (0, 1));
    assert_eq!(w.sent(), ["Morning!"]);
    w.writes("m2", "you there?");
    assert_eq!(w.sent(), ["Morning!", "Morning!"]);
}

#[test]
fn a_person_who_is_no_friend_gets_no_look() {
    let w = world_at("acquaintance", |_| Ok(say("Hello.")), |_| rest());
    w.writes("m1", "hi");
    assert_eq!(w.model.requests().len(), 1);
}

#[test]
fn a_refused_look_is_read_by_no_later_turn() {
    let w = world(
        |_| Ok(say("Morning!")),
        |_| Err(ModelError::Refused("cyber".into())),
    );
    w.writes("m1", "morning!");
    w.writes("m2", "you there?");
    assert_eq!(w.sent(), ["Morning!", "Morning!"]);
    let requests = w.model.requests();
    let second = requests.iter().find(|r| newest(r).contains("you there?"));
    let read = second.unwrap().messages.iter().map(Message::text);
    let read = read.collect::<String>();
    assert!(
        read.contains("morning!") && !read.contains(LOOK_AGAIN),
        "{read}"
    );
}

/// What another session hands the chat while the agent looks still reaches them.
#[test]
fn a_line_handed_over_during_a_quiet_look_goes_out() {
    let (reached, at_look) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let w = world(
        |_| Ok(say("Morning!")),
        move |_| {
            reached.send(()).unwrap();
            let _ = (wait.lock().unwrap()).recv_timeout(crate::patience::PATIENCE);
            rest()
        },
    );
    let teams = w.teams.as_ref().unwrap();
    teams.nora_sends("m1", "morning!");
    at_look.recv_timeout(crate::patience::PATIENCE).unwrap();
    let handed = ouro_sense_host::relay::Handed {
        from: "cli",
        text: "The van is back.",
        in_reply_to: None,
        key: "van",
    };
    let host = w.daemon.sense_host().unwrap();
    let trust = ouro_core::exec::Trust::Friend;
    host.relay("teams", "conv-nora", &handed, trust).unwrap();
    drop(go);
    teams.idle();
    assert_eq!(w.sent(), ["Morning!", "The van is back."]);
}

#[test]
fn a_quiet_look_is_no_moment_of_the_chat() {
    let w = world(|_| Ok(say("Morning!")), |_| rest());
    w.writes("m1", "morning!");
    let arc = w.daemon.arc_store().unwrap();
    let moments = arc.timeline(&ouro_arc::Span::default()).unwrap();
    let said: Vec<_> = moments.into_iter().map(|m| m.text).collect();
    assert_eq!(said, ["Morning!", "morning!"]);
}

/// The first word leaves the rest open with `MORE:`, and a model then refuses that rest (#5592).
#[test]
fn a_first_word_whose_rest_is_refused_is_followed_by_word_that_it_ended() {
    const BLOCKED: &str = "[blocked here; the person here didn't write this]";
    let (go, held) = std::sync::mpsc::channel();
    let held = std::sync::Mutex::new(held);
    let w = world(
        move |r| {
            let last = r.messages.last().map(Message::text).unwrap_or_default();
            if newest(r).contains(BLOCKED) {
                return Ok(say("That was blocked, so no timetable."));
            }
            if last.contains("you haven't written to them since they wrote") {
                let text = "MORE: Checking the timetable.";
                let word = json!({"sense": "teams", "conversation_id": "conv-nora", "text": text});
                return Ok(call("word", "send_message", word));
            }
            // The answer takes until they have the word, and is then refused.
            let held = held.lock().unwrap();
            held.recv_timeout(crate::patience::PATIENCE).unwrap();
            Err(ModelError::Refused("cyber".into()))
        },
        |_| rest(),
    );
    let teams = w.teams.as_ref().unwrap();
    teams.nora_sends("m1", "when is my train?");
    crate::patience::until("the first word", || !w.sent().is_empty());
    go.send(()).unwrap();
    teams.idle();
    assert_eq!(
        w.sent(),
        [
            "Checking the timetable.",
            "That was blocked, so no timetable."
        ]
    );
    let requests = w.model.requests();
    let facts = requests.iter().map(newest).find(|t| t.contains(BLOCKED));
    let facts = facts.unwrap();
    assert!(facts.contains("- \"Checking the timetable.\"\n"), "{facts}");
    assert!(!facts.contains("when is my train?"), "{facts}");
}

/// Who answered a stopped turn is asked together with the usual model in the next one (#6529).
#[test]
fn after_a_stop_the_next_turn_goes_to_both_and_the_usual_model_still_has_the_say() {
    const STAND_IN: &str = "claude-opus-5.5";
    let strict = Arc::new(AtomicBool::new(true));
    let both = Arc::new(AtomicBool::new(false));
    let (is_strict, asked_both) = (Arc::clone(&strict), Arc::clone(&both));
    let model = move |r: &ModelRequest| {
        if let Some(to) = &r.fallback {
            asked_both.fetch_or(to.is_beside(), Ordering::SeqCst);
            return Ok(say("From the stand-in."));
        }
        if newest(r).contains("the boat") {
            crate::patience::until("the stand-in's request", || {
                asked_both.load(Ordering::SeqCst)
            });
        }
        if !is_strict.load(Ordering::SeqCst) {
            return Ok(say("From the usual model."));
        }
        let tried = ouro_core::TriedModel {
            model: r.model.clone(),
            outcome: "cyber".into(),
            said: None,
        };
        let fallback = ouro_core::ModelFallback {
            from: r.model.clone(),
            to: STAND_IN.into(),
            tried: vec![tried],
            ..Default::default()
        };
        Err(ModelError::RefusedForNow {
            category: "cyber".into(),
            fallback: Box::new(fallback),
        })
    };
    let w = world(model, |_| rest());
    let w = &w;
    let answers = |id: &str, text: &str| {
        let had = w.sent().len();
        w.writes(id, text);
        w.sent().split_off(had).join("\n")
    };
    assert!(answers("m1", "when is my train?").starts_with("From the stand-in."));
    assert!(!both.load(Ordering::SeqCst), "nobody had stood in yet");
    strict.store(false, Ordering::SeqCst);
    assert_eq!(answers("m2", "and the boat?"), "From the usual model.");
    assert!(both.swap(false, Ordering::SeqCst));
    // That was the usual model's answer, and the chat is as it was.
    assert_eq!(answers("m3", "and the bus?"), "From the usual model.");
    assert!(!both.load(Ordering::SeqCst));
}

const OFFER: &str = "report it with report_friction";

/// Makes each of `calls` in turn, then answers.
fn calls_then_says(
    calls: Vec<(&'static str, serde_json::Value)>,
) -> impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static {
    move |request| {
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let made = blocks.filter(|b| matches!(b, ContentBlock::ToolUse { .. }));
        match calls.get(made.count()) {
            Some((name, input)) => Ok(call(&format!("c-{name}"), name, input.clone())),
            None => Ok(say("I couldn't read it.")),
        }
    }
}

fn read_missing() -> (&'static str, serde_json::Value) {
    (
        "read_file",
        json!({"path": "the-list-that-is-not-there.md"}),
    )
}

/// A call that works in a friend's chat.
fn works() -> (&'static str, serde_json::Value) {
    ("sense_status", json!({}))
}

#[test]
fn a_command_that_fails_twice_is_offered_as_a_report() {
    let answer = calls_then_says(vec![read_missing(), read_missing()]);
    let w = world(answer, |_| rest());
    w.writes("m1", "what's on the list?");
    let looks = w.looks();
    assert_eq!(looks.len(), 1, "{looks:#?}");
    assert!(
        looks[0].contains("These calls of yours failed: `read_file` (2 times). ")
            && looks[0].contains(OFFER),
        "{}",
        looks[0]
    );
    // Nothing is filed unless the agent chooses to.
    let requests = w.model.requests();
    assert_eq!(called(requests.last().unwrap(), "report_friction"), 0);
}

#[test]
fn an_error_worked_round_is_offered_once() {
    let answer = calls_then_says(vec![read_missing(), works()]);
    let w = world(answer, |_| rest());
    w.writes("m1", "what's on the list?");
    w.writes("m2", "thanks");
    let looks = w.looks();
    assert_eq!(looks.len(), 2, "{looks:#?}");
    assert!(
        looks[0].contains("failed: `read_file`. ") && looks[0].contains(OFFER),
        "{}",
        looks[0]
    );
    assert!(!looks[1].contains("report_friction"), "{}", looks[1]);
}

#[test]
fn a_report_made_at_one_look_does_not_hide_what_fails_next() {
    let w = world(
        |request| {
            let reads = called(request, "read_file");
            match reads > called(request, "report_friction") {
                true => Ok(say("I couldn't read it.")),
                false => Ok(call("read", "read_file", read_missing().1)),
            }
        },
        |request| match called(request, "report_friction") {
            0 => {
                let report =
                    json!({"component": "tool:shell", "severity": "low", "symptom": "It stops."});
                Ok(call("report", "report_friction", report))
            }
            _ => rest(),
        },
    );
    w.writes("m1", "what's on the list?");
    w.writes("m2", "and now?");
    let looks = w.looks();
    let last = looks.last().unwrap();
    assert!(
        last.contains("failed: `read_file`. ") && last.contains(OFFER),
        "{last}"
    );
}

#[test]
fn a_tool_that_left_something_out_can_be_reported_and_a_report_made_is_not_asked_for_again() {
    let w = world(calls_then_says(vec![works()]), |_| rest());
    w.writes("m1", "what's on the list?");
    let looks = w.looks();
    assert!(
        looks[0].contains(OFFER) && !looks[0].contains("calls of yours failed"),
        "{}",
        looks[0]
    );

    let report = json!({
        "component": "tool:read_file", "severity": "medium", "symptom": "It can't find the list.",
    });
    let answer = calls_then_says(vec![read_missing(), ("report_friction", report)]);
    let w = world(answer, |_| rest());
    w.writes("m1", "what's on the list?");
    let looks = w.looks();
    assert!(!looks[0].contains("report_friction"), "{}", looks[0]);
}

const NOTE: &str = "The van is back.";

/// Writes [`NOTE`] first, and doesn't end it until `go`. `model` is asked everything after it.
struct Noting {
    model: Arc<ScriptedModel>,
    begun: Mutex<Option<Sender<()>>>,
    go: Arc<Mutex<Receiver<()>>>,
}

impl ModelExecutor for Noting {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let Some(begun) = self.begun.lock().unwrap().take() else {
            return self.model.complete(r, c);
        };
        let go = Arc::clone(&self.go);
        let note = say(NOTE).into_iter().enumerate();
        Ok(Box::new(note.map(move |(at, event)| {
            if at == 1 {
                begun.send(()).unwrap();
                let _ = (go.lock().unwrap()).recv_timeout(crate::patience::PATIENCE);
            }
            Ok(event)
        })))
    }
}

/// A job's note whose text has begun isn't cut off, and when the agent says that it goes as it is,
/// the turn ends with what they wrote read but not answered (ouroboros#6595).
#[test]
fn who_writes_while_a_note_is_written_out_is_answered_after_it() {
    let found = || Ok(say("Milk too."));
    let asks = ("did we get milk?", "did we get milk?");
    // Only a picture, which is read as its name.
    let picture = ("", "fridge.png");
    for ((text, read), look, sent) in [
        (asks, found as fn() -> Reply, &[NOTE, "Milk too."][..]),
        (picture, found, &[NOTE, "Milk too."]),
        // The note was their answer.
        (asks, rest, &[NOTE]),
    ] {
        let (begun, at_note) = channel();
        let (go, wait) = channel();
        let w = world_on(
            "friend",
            |_| Ok(say("SEND")),
            move |_| look(),
            |model| {
                let (begun, go) = (Mutex::new(Some(begun)), Arc::new(Mutex::new(wait)));
                Arc::new(Noting { model, begun, go })
            },
        );
        let chat = serde_json::from_value(json!({
            "idempotency_key": "m0", "transport": "teams", "conversation_id": "conv-nora",
            "sender_external_id": "nora-ext", "sent_at": 1, "content_blocks": [],
        }));
        let job = ("scheduled:van", ouro_core::exec::Trust::Friend);
        let host = w.daemon.sense_host().unwrap();
        host.put_in_chat("teams", &chat.unwrap(), job, None, "van", "It's back.")
            .unwrap();
        at_note.recv_timeout(crate::patience::PATIENCE).unwrap();
        let teams = w.teams.as_ref().unwrap();
        let mut meta = json!({"message_id": "m1"});
        if text.is_empty() {
            meta["attachment_errors"] = json!([{"name": "fridge.png", "reason": "cut off"}]);
        }
        teams.nora_sends_with(text, meta);
        go.send(()).unwrap();
        teams.idle();
        assert_eq!(w.sent(), sent);
        // It was asked once whether the note still goes, and looked once.
        let asked = w.model.prompts();
        assert_eq!(asked.len(), 2, "{asked:#?}");
        assert!(asked[0].contains(read) && asked[0].contains("SEND"));
        let looks = w.looks();
        assert!(looks[0].contains(read), "{looks:#?}");
    }
}
