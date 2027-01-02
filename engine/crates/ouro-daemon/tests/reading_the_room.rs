//! Before it answers in a chat, the agent sees who a message was for and one quick guess at what
//! it wants (ouroboros#4120). The guess never holds the reply up, and never decides it.

use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason,
};
use ouro_daemon::{Daemon, LaneExecutorRegistry, TurnRequest};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::identity::{GroupChat, Participant};
use ouro_sense_host::runner::ReplyTo;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const READ: &str = "a quick read of what this message wants (a guess; you choose): ";
const HELLO: &str = "you haven't spoken in this group yet";

/// Answers `Some` text at once, or with `None` only stops when it is told to.
struct Says(Option<&'static str>, Mutex<Vec<Vec<Message>>>, Mutex<bool>);

impl Says {
    fn new(text: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self(text, Mutex::default(), Mutex::default()))
    }

    /// The context of the newest message it was asked with.
    fn told(&self) -> String {
        let asked = self.1.lock().unwrap();
        turn_context_of(asked.last().unwrap().last().unwrap())
            .unwrap()
            .to_string()
    }
}

impl ModelExecutor for Says {
    fn complete(&self, req: &ModelRequest, stop: &CancelToken) -> Result<ModelStream, ModelError> {
        self.1.lock().unwrap().push(req.messages.clone());
        stop.dispatch_model(req.asked_model(), None, None);
        let Some(text) = self.0 else {
            let began = Instant::now();
            while !stop.is_cancelled() && began.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(5));
            }
            *self.2.lock().unwrap() = stop.is_cancelled();
            return Err(ModelError::Cancelled);
        };
        let events = [
            ModelEvent::TextDelta(text.into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// A daemon that serves its chats, whose quick question `inner` answers.
fn serving(dir: &tempfile::TempDir, outward: &Arc<Says>, inner: &Arc<Says>) -> Daemon {
    let root = dir.path().join("pip.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "Pip", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Be a friend.").unwrap();
    let daemon = Daemon::open(&root).unwrap();
    let lanes = LaneExecutorRegistry::new(Arc::clone(outward) as Arc<dyn ModelExecutor>);
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(inner) as Arc<dyn ModelExecutor>));
    daemon.interrupted_turns().unwrap();
    daemon
}

fn from(who: &str, chat: &str, text: &str) -> TurnRequest {
    let mut req = TurnRequest::new(&format!("imessage:{chat}"), text);
    req.transport = Some("imessage".into());
    req.sender_name = Some(who.into());
    req.reply_to = Some(ReplyTo {
        sense: "imessage".into(),
        conversation_id: chat.into(),
        message_id: None,
        in_reply_to: None,
    });
    req
}

fn in_group(who: &str, text: &str) -> TurnRequest {
    let person = |name: &str| Participant {
        handle: name.into(),
        friend: Some((name.into(), name.to_lowercase())),
        saved: None,
    };
    let mut req = from(who, "trip", text);
    req.group = Some(GroupChat {
        name: Some("Trip".into()),
        participants: vec![person("Nora"), person("Kit")],
    });
    req
}

#[test]
fn a_group_turn_sees_whose_message_it_is_and_still_says_what_it_chooses() {
    let dir = tempfile::tempdir().unwrap();
    let (outward, inner) = (Says::new(Some("Hi all, I'm Pip.")), Says::new(Some("D")));
    let daemon = serving(&dir, &outward, &inner);
    let report = daemon
        .run_turn(&in_group("Nora", "Kit, did you book it?"), &*outward)
        .unwrap();
    let told = outward.told();
    assert!(told.contains("from Nora, for Kit, not you"), "{told}");
    assert!(told.contains(&format!("{READ}nothing from you")), "{told}");
    assert!(told.contains(HELLO), "{told}");
    assert_eq!(report.text, "Hi all, I'm Pip.");

    daemon
        .run_turn(&in_group("Kit", "Yes, at noon"), &*outward)
        .unwrap();
    let told = outward.told();
    assert!(!told.contains(HELLO), "{told}");
    assert!(
        told.contains("- \"Hi all, I'm Pip.\": Kit wrote <1m later: \"Yes, at noon\""),
        "{told}"
    );
    // The quick question is a call this chat made, as its answer is.
    let spent = daemon.arc_store().unwrap().spent_since(0).unwrap();
    let chat = spent.iter().filter(|s| s.job == "imessage:trip");
    assert_eq!(chat.map(|s| s.calls).sum::<u64>(), 4, "{spent:?}");
}

#[test]
fn someone_who_wants_to_be_heard_is_shown_as_that_in_a_chat_of_two() {
    let dir = tempfile::tempdir().unwrap();
    let (outward, inner) = (Says::new(Some("Oh Frank.")), Says::new(Some("C")));
    let daemon = serving(&dir, &outward, &inner);
    let req = from("Frank", "frank", "long day. mum didn't know me today");
    daemon.run_turn(&req, &*outward).unwrap();
    let told = outward.told();
    assert!(told.contains(&format!("{READ}to be heard")), "{told}");
    let ContentBlock::Text { text, .. } = &inner.1.lock().unwrap()[0][0].content[0] else {
        panic!("the question is text")
    };
    assert!(text.contains("Frank: long day."), "{text}");
}

#[test]
fn a_slow_answer_to_the_question_holds_nothing_up() {
    let dir = tempfile::tempdir().unwrap();
    let (outward, inner) = (Says::new(Some("Noon.")), Says::new(None));
    let daemon = serving(&dir, &outward, &inner);
    let began = Instant::now();
    let report = daemon
        .run_turn(&in_group("Nora", "Pip, what time?"), &*outward)
        .unwrap();
    assert_eq!(report.text, "Noon.");
    assert!(began.elapsed() < Duration::from_secs(10), "it waited");
    let told = outward.told();
    assert!(told.contains("from Nora, for you"), "{told}");
    assert!(!told.contains(READ), "{told}");
    let give_up = Instant::now() + Duration::from_secs(30);
    while !*inner.2.lock().unwrap() {
        assert!(Instant::now() < give_up, "the late question went on");
        std::thread::sleep(Duration::from_millis(5));
    }
}
