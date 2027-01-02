#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::providers::LaneExecutorRegistry;
use crate::sampling::LaneSampler;
use crate::{Daemon, TurnRequest, alone_with};
use ouro_core::telemetry::MemorySink;
use ouro_core::{
    ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, StopReason,
    ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::runner::ReplyTo;
use serde_json::json;
use std::sync::Mutex;

const ASK: &str = "how's everything else?";
const YES: &str = r#"{"asked":true}"#;
const THINGS: &str = r#"Here: {"things":["Larkspur on iPhone","the garden  plan",""]}"#;

/// Answers the two questions, and has a turn write to them until the list comes back.
struct Model {
    asked: &'static str,
    things: &'static str,
    questions: Mutex<Vec<String>>,
    steps: Mutex<Vec<String>>,
}

impl ModelExecutor for Model {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let sent = serde_json::to_string(&req.messages).unwrap();
        let text = |text: &str| vec![ModelEvent::TextDelta(text.into())];
        let question = |answer: &str| {
            self.questions.lock().unwrap().push(sent.clone());
            text(answer)
        };
        let events = if sent.contains("Do they ask how everything") {
            question(self.asked)
        } else if sent.contains("which things would they expect") {
            question(self.things)
        } else {
            let mut steps = self.steps.lock().unwrap();
            steps.push(sent.clone());
            if sent.contains("these are the main open things") && steps.len() > 1 {
                text("All of it.")
            } else {
                // Whether they asked is found out beside the turn, which doesn't wait for that.
                std::thread::sleep(Duration::from_millis(20));
                let id = steps.len().to_string();
                let send = ContentBlock::tool_use(&id, "send_message", send("kit", &id));
                vec![
                    ModelEvent::Block(send),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            }
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn send(to: &str, text: &str) -> Value {
    json!({"sense": "imessage", "conversation_id": to, "text": text})
}

fn to_kit() -> ReplyTo {
    ReplyTo {
        sense: "imessage".into(),
        conversation_id: "kit".into(),
        message_id: None,
        in_reply_to: None,
    }
}

struct Sends;

impl ToolExecutor for Sends {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "send_message",
            "Sends.",
            json!({"type":"object"}),
        )]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        match call.input["text"].as_str() {
            Some("lost") => ToolOutcome::error("not sent"),
            _ => ToolOutcome::ok(json!({"delivered": true}).to_string()),
        }
    }
}

struct Pip {
    dir: tempfile::TempDir,
    model: Arc<Model>,
}

impl Pip {
    fn new(asked: &'static str, things: &'static str) -> Self {
        let pip = Self {
            dir: tempfile::tempdir().unwrap(),
            model: Arc::new(Model {
                asked,
                things,
                questions: Mutex::default(),
                steps: Mutex::default(),
            }),
        };
        pip.put(
            "agent.json",
            &json!({
                "version": 2, "name": "pip",
                "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
                "agentFacing": {"provider": "synthetic", "model": "synthetic-1"}
            })
            .to_string(),
        );
        for name in ["Kit Lund", "Nora"] {
            pip.friend(name, "family");
        }
        pip
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("pip.ouro")
    }

    fn put(&self, file: &str, text: &str) {
        let file = self.root().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn friend(&self, name: &str, trust: &str) {
        let mut id = name.to_lowercase().replace(' ', "-");
        if trust != "family" {
            id = format!("{id}-{trust}");
        }
        let friend = json!({"id":id,"name":name,"kind":"human","trustLevel":trust});
        self.put(&format!("friends/{id}.json"), &friend.to_string());
    }

    fn card(&self, id: &str, status: &str, day: u8, asked: &str) {
        let card = format!(
            "---\ntitle: About {id}\nstatus: {status}\nupdated: 2027-01-{day:02}\n---\n# {id}\n\n\
             ## Asked for\n\n{asked}\n\n## Notes\n- **1 January, Kit:** \"not an ask\"\n"
        );
        self.put(&format!("desk/{id}/task.md"), &card);
    }

    fn list(&self, friend: &str) -> Option<Listed> {
        let sink = Arc::new(MemorySink::default());
        let lanes = LaneExecutorRegistry::new(Arc::clone(&self.model) as _);
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "m");
        list(
            &MemoryReader::new(Arc::new(sampler), sink),
            &SecretRedactor::default(),
            &self.root(),
            (friend, &HashSet::new(), ASK),
            &TelemetryEvent::new(
                "daemon",
                "open_things",
                ouro_core::telemetry::Level::Info,
                0,
            ),
            &CancelToken::new(),
            &AtomicBool::new(false),
        )
    }

    fn questions(&self) -> Vec<String> {
        std::mem::take(&mut *self.model.questions.lock().unwrap())
    }
}

#[test]
fn what_they_have_open_comes_back_with_one_text_to_them() {
    let pip = Pip::new(YES, THINGS);
    pip.card(
        "apps/larkspur",
        "processing",
        2,
        "- **1 January, Kit:** \"ship it\"",
    );
    let daemon = Daemon::open(pip.root())
        .unwrap()
        .with_tools(Box::new(Sends));
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(&pip.model) as _));
    let mut req = TurnRequest::new("imessage:kit", ASK);
    req.trust = Trust::Family;
    req.inbound_key = Some("message-1".into());
    req.transport = Some("imessage".into());
    req.friend_id = Some("kit-lund".into());
    req.reply_to = Some(to_kit());
    let report = daemon
        .run_turn_arc(&req, Arc::clone(&pip.model) as _)
        .unwrap();
    assert_eq!(report.status, "completed", "{}", report.text);
    let steps = pip.model.steps.lock().unwrap();
    assert!(!steps[0].contains(USE.split('"').next().unwrap()));
    let last = steps.last().unwrap();
    assert_eq!(last.matches("Larkspur on iPhone").count(), 1, "{last}");
}

#[test]
fn a_card_held_from_the_chat_is_left_out_without_a_word() {
    let pip = Pip::new(YES, THINGS);
    for id in ["apps/larkspur", "home/picnic"] {
        pip.card(id, "processing", 2, "- **1 January, Kit:** \"ship it\"");
    }
    let held = HashSet::from(["picnic".to_owned()]);
    let found = asks(&pip.root(), "kit-lund", &held);
    assert_eq!(found.open.len(), 1);
    assert!(!found.unread);
    assert_eq!(asks(&pip.root(), "kit-lund", &HashSet::new()).open.len(), 2);
}

/// A list under way, and the thread that makes it.
fn open_things(asked: bool) -> (OpenThings, mpsc::Sender<Listed>) {
    let (send, made) = mpsc::channel();
    let open = OpenThings {
        asked: Arc::new(AtomicBool::new(asked)),
        made: Mutex::new(Some(made)),
        asking: CancelToken::new(),
    };
    (open, send)
}

fn listed() -> Listed {
    Listed {
        things: vec!["Larkspur".into()],
        note: "name them".into(),
    }
}

#[test]
fn the_list_comes_once_and_beside_what_the_receipt_says() {
    let go = CancelToken::new();
    let (open, made) = open_things(true);
    made.send(listed()).unwrap();
    assert_eq!(open.with("not a receipt", &go), None);
    let receipt = json!({"delivered": true, "note": "Don't send it again."}).to_string();
    let back: Value = serde_json::from_str(&open.with(&receipt, &go).unwrap()).unwrap();
    assert_eq!(
        back,
        json!({
            "delivered": true,
            "open_things": ["Larkspur"],
            "note": "Don't send it again. name them"
        })
    );
    assert_eq!(open.with(&receipt, &go), None);
}

#[test]
fn a_turn_waits_for_the_list_only_when_they_asked_for_everything() {
    let go = CancelToken::new();
    // Not known yet: nobody waits, and a later text may still bring it.
    let (open, made) = open_things(false);
    assert_eq!(open.wait_for_it(&go), None);
    made.send(listed()).unwrap();
    open.asked.store(true, Ordering::SeqCst);
    assert_eq!(open.wait_for_it(&go), Some(listed()));

    let (open, made) = open_things(true);
    std::thread::scope(|s| {
        let waits = s.spawn(|| open.wait_for_it(&go));
        made.send(listed()).unwrap();
        assert_eq!(waits.join().unwrap(), Some(listed()));
    });

    // None could be made, or the turn was stopped meanwhile.
    let (open, made) = open_things(true);
    drop(made);
    assert_eq!(open.wait_for_it(&go), None);
    let (open, _made) = open_things(true);
    go.cancel();
    assert_eq!(open.wait_for_it(&go), None);
}

#[test]
fn only_their_own_open_asks_are_read() {
    let pip = Pip::new(YES, THINGS);
    pip.card(
        "apps/larkspur",
        "processing",
        2,
        "- **1 January, 9:00am, Kit:** \"ship it\"\n  - [x] the icon\n  - [ ] one\n  - [ ] two\n  \
         - [ ] three\n  - [ ] four\n  - [ ] five\n\
         - **1 January, Nora:** \"a surprise for Kit\"\n  - [ ] the cake\n\
         - **1 January, Kit:** \"all of this is done\"\n  - [x] yes",
    );
    pip.card(
        "home/garden",
        "paused",
        3,
        "- **2 January, Pip promised Kit Lund:** a plan",
    );
    pip.card("home/fence", "done", 4, "- **2 January, Kit:** \"mend it\"");
    let told = pip.list("kit-lund").unwrap();
    assert_eq!(told.things, ["Larkspur on iPhone", "the garden plan"]);
    assert_eq!(told.note, USE);
    let [_, asked] = &pip.questions()[..] else {
        panic!("two questions are asked");
    };
    let garden = r#"- home, \"About home/garden\": they said a plan\n"#;
    let app = r#"- apps, \"About apps/larkspur\": they said \"ship it\"; still open: one; two; three; four; 1 more\n\n"#;
    assert!(asked.contains(&format!("{garden}{app}")), "{asked}");
    for other in ["cake", "surprise", "all of this", "mend it", "not an ask"] {
        assert!(!asked.contains(other), "{other}: {asked}");
    }
}

#[test]
fn an_ask_that_may_be_a_namesakes_is_not_theirs() {
    let pip = Pip::new(YES, THINGS);
    pip.card(
        "apps/one",
        "processing",
        2,
        "- **1 January, Kit:** \"ship it\"",
    );
    let full = "- **1 January, Kit Lund:** \"mend it\"";
    pip.card("apps/two", "processing", 2, full);
    let read = |friend: &str| {
        pip.list(friend);
        let asked = pip.questions().pop().unwrap_or_default();
        (asked.contains("ship it"), asked.contains("mend it"))
    };
    // A stranger asks for nothing that a card keeps.
    pip.friend("Kit", "stranger");
    assert_eq!(read("kit-lund"), (true, true));
    // Cards that say only Kit may now mean either.
    pip.friend("Kit", "family");
    assert_eq!(read("kit-lund"), (false, true));
    assert_eq!(read("kit"), (false, false));
    pip.friend("Kit Lund", "friend");
    assert_eq!(read("kit-lund"), (false, false));
}

#[test]
fn nothing_is_told_when_it_was_not_asked_or_could_not_be_made() {
    let ask = "- **1 January, Kit:** \"ship it\"";
    for (asked, things, questions) in [
        (r#"{"asked":false}"#, THINGS, 1),
        ("I think so", THINGS, 1),
        (YES, r#"{"things":[]}"#, 2),
        (YES, "none", 2),
    ] {
        let pip = Pip::new(asked, things);
        pip.card("apps/larkspur", "processing", 2, ask);
        assert_eq!(pip.list("kit-lund"), None, "{asked} {things}");
        assert_eq!(pip.questions().len(), questions);
        // Nothing is asked about somebody who has nothing open, or whom the agent doesn't know.
        assert_eq!(pip.list("nora").or(pip.list("sam")), None);
        assert!(pip.questions().is_empty());
    }
}

#[test]
fn what_was_not_read_is_said() {
    let pip = Pip::new(YES, THINGS);
    let long = format!("- **1 January, Kit:** \"{}\"\n", "word ".repeat(60));
    pip.card("apps/larkspur", "processing", 2, &long.repeat(600));
    pip.put("desk/apps/broken/task.md", "");
    std::fs::write(pip.root().join("desk/apps/broken/task.md"), [0xff]).unwrap();
    let told = pip.list("kit-lund").unwrap().note;
    assert!(
        told.contains("oldest asks weren't looked through"),
        "{told}"
    );
    assert!(told.contains("cards couldn't be read"), "{told}");
}

#[test]
fn only_somebody_alone_with_the_agent_is_listed_to() {
    let mut req = TurnRequest::new("imessage:kit", ASK);
    req.transport = Some("imessage".into());
    req.friend_id = Some("kit".into());
    req.trust = Trust::Family;
    assert_eq!(alone_with(&req), Some("kit"));
    req.group = Some(GroupChat::default());
    assert_eq!(alone_with(&req), None);
    req.group = None;
    req.trust = Trust::Friend;
    assert_eq!(alone_with(&req), None);
}
