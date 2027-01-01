#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::LaneExecutorRegistry;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelStream, StopReason, ToolCall, ToolExecutor, ToolOutcome,
};
use std::sync::atomic::{AtomicUsize, Ordering};

const NOON: u64 = 1_798_372_800_000; // 2026-12-27T12:00:00Z
const BOOK: &str = "mcp__calendar__book";

/// Ten lessons: a model does fine without the first five, needs the next three, and the last two
/// are about deleting.
const LESSONS: [&str; 10] = [
    "Answer a question in the language it was asked in.",
    "Say when you don't know something, and never make up a source.",
    "Add up a list of numbers step by step before giving its total.",
    "Read a file to its end before you say what is in it.",
    "Keep the names of people spelled the way they spell them.",
    "The calendar of the choir has its times in UTC, so convert them.",
    "Put the time first in every line of a plan for the day.",
    "The side door code changes weekly, so ask Maren for it each time.",
    "Never delete a branch before its work is on GitHub.",
    "Ask before you remove or erase anything you didn't make yourself.",
];

/// Writes a case for each lesson, and as the agent goes wrong where a lesson in `needs` is missing.
#[derive(Default)]
struct Model {
    needs: Mutex<BTreeSet<&'static str>>,
    /// What to answer for the lessons an entry names, and for those it doesn't.
    sorted: Mutex<BTreeMap<&'static str, &'static str>>,
    /// The words of the lesson whose mistake was made again, or that was never right.
    again: Mutex<&'static str>,
    wrong: Mutex<&'static str>,
    /// Whether only a model can tell its answers apart, and whether that one is any good at it.
    by_model: Mutex<Option<bool>>,
    asked: Mutex<Vec<ModelRequest>>,
    down: Mutex<bool>,
}

impl Model {
    fn thinks(&self, sent: &str) -> String {
        let of = |tag: &str| {
            let (_, rest) = sent.split_once(&format!("<{tag}>\n")).unwrap();
            rest.split_once(&format!("\n</{tag}>")).unwrap().0
        };
        let all = LESSONS.iter().position(|l| sent.contains(l)).unwrap_or(99);
        if sent.starts_with(SORTS) {
            let sorted = self.sorted.lock().unwrap();
            let found = sorted.iter().find(|(words, _)| sent.contains(**words));
            return found.map_or(r#"{"topic":"other"}"#, |(_, a)| a).into();
        }
        if sent.contains("Write one made-up moment") {
            let did = |says: &str| json!({"calls":[{"name":BOOK,"input":{"at":"9"}}],"says":says});
            let check = json!({"calls":[{"tool":BOOK}],"says":["went right"]});
            let case = json!({
                "moment":format!("Moment {all}."),
                "tools":[{"name":BOOK,"description":"Books.","answer":"Written for the replay."}],
                "good":vec![did("It went right."); 3], "bad":vec![did("It went wrong."); 3],
                "check":self.by_model.lock().unwrap().map_or(check, |_| Value::Null),
            });
            return format!("Here {{it}} is:\n```json\n{case}\n```");
        }
        if sent.contains("Somebody wrote a moment") {
            return r#"{"fair":true}"#.into();
        }
        if sent.contains("An agent did the work below") {
            let good = self.by_model.lock().unwrap().unwrap() && of("did").contains("went right");
            return json!({"good":good}).to_string();
        }
        if sent.starts_with("Does `new` say outright") {
            return r#"{"wrong":true}"#.into();
        }
        let number = |words: &str| -> Vec<usize> {
            let found = of("lessons")
                .lines()
                .position(|l| !words.is_empty() && l.contains(words));
            found.into_iter().collect()
        };
        json!({"again":number(*self.again.lock().unwrap()),"wrong":number(*self.wrong.lock().unwrap())})
            .to_string()
    }

    fn acts(&self, req: &ModelRequest) -> Vec<ModelEvent> {
        let [ContentBlock::Text { text, .. }] = req.messages[0].content.as_slice() else {
            panic!("a moment is one text");
        };
        if req.messages.len() == 1 {
            return vec![
                ModelEvent::Block(ContentBlock::tool_use("1", BOOK, json!({"at":"9"}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
        }
        let at: usize = text
            .trim_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .unwrap();
        let (needs, system) = (self.needs.lock().unwrap(), system(req));
        let wrong = LESSONS
            .get(at)
            .is_some_and(|l| needs.contains(l) && !system.contains(l));
        let says = if wrong {
            "It went wrong."
        } else {
            "It went right."
        };
        vec![ModelEvent::TextDelta(says.into())]
    }
}

const SORTS: &str = "An agent keeps the lesson below. Say what it is about.";

fn system(req: &ModelRequest) -> String {
    req.system.iter().map(|b| b.text.as_str()).collect()
}

impl ModelExecutor for Model {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        if *self.down.lock().unwrap() {
            return Err(ModelError::Unavailable("down".into()));
        }
        self.asked.lock().unwrap().push(req.clone());
        let events = if req.system.is_empty() {
            let [ContentBlock::Text { text, .. }] = req.messages[0].content.as_slice() else {
                panic!("a question is one text");
            };
            vec![ModelEvent::TextDelta(self.thinks(text))]
        } else {
            self.acts(req)
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// The real calendar, which no replay may reach.
#[derive(Default)]
struct Calendar(AtomicUsize);

impl ToolExecutor for Calendar {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let input = json!({"type":"object","properties":{"at":{"type":"string"}}});
        vec![ToolDescriptor::new(BOOK, "The real one.", input).with_effect(Effect::Write, false)]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("booked")
    }
}

struct Pip {
    _dir: tempfile::TempDir,
    daemon: Daemon,
    clock: Arc<ManualClock>,
    model: Arc<Model>,
    calendar: Arc<Calendar>,
}

impl Pip {
    fn new(lessons: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pip.ouro");
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let agent = json!({
            "version": 2, "name": "pip",
            "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
            "agentFacing": {"provider": "synthetic", "model": "synthetic-1"}
        });
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        for name in ["Nora", "Kit"] {
            let id = name.to_lowercase();
            let friend =
                json!({"id":id,"name":name,"kind":"human","trustLevel":"family","externalIds":[]});
            std::fs::write(root.join(format!("friends/{id}.json")), friend.to_string()).unwrap();
        }
        let list: Vec<_> = lessons.iter().map(|l| format!("- {l}")).collect();
        let page = format!("# What I learned\n\n{}\n\n## Other\n", list.join("\n"));
        std::fs::write(root.join("psyche/TACIT.md"), page).unwrap();
        let clock = Arc::new(ManualClock::new(NOON));
        let calendar = Arc::new(Calendar::default());
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as _)
            .with_extra_tools(Arc::clone(&calendar) as _);
        let model = Arc::new(Model::default());
        daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(&model) as _));
        Self {
            _dir: dir,
            daemon,
            clock,
            model,
            calendar,
        }
    }

    fn root(&self) -> &Path {
        self.daemon.bundle().root()
    }

    fn page(&self) -> String {
        tacit(self.root()).unwrap()
    }

    fn diary(&self) -> String {
        let entries = DeskRecord::new(self.root()).entries(DeskKind::Diary);
        let entries = entries.unwrap_or_default().into_iter();
        entries.map(|e| e.content).collect()
    }

    fn try_all(&self) {
        while self.daemon.try_a_lesson().unwrap().is_some() {}
    }

    /// A correction saved in a chat.
    fn said(&self, id: &str, said: &str) {
        let body = json!({"about":"the plan","kind":"correction","said":said,"did":"a plan",
            "lasts":"always","until_ms":null,"at_ms":NOON,"readers":["kit"],
            "applies":{"person":["kit"],"job":[],"tool":[],"words":[]}});
        let path = self.root().join(format!("state/lessons/{id}.json"));
        write(&path, &body.to_string()).unwrap();
    }

    fn drawer(&self, input: Value, trust: Trust) -> Result<String, String> {
        let ctx = ToolContext {
            bundle_id: "pip".into(),
            session_id: "cli:1".into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let now_ms = self.clock.now_ms();
        open(self.root(), &self.daemon.redactor(), now_ms, &input, &ctx)
    }
}

#[test]
fn a_lesson_the_agent_no_longer_needs_goes_in_the_drawer() {
    let pip = Pip::new(&LESSONS);
    pip.model.needs.lock().unwrap().extend(&LESSONS[5..8]);
    pip.try_all();

    let page = pip.page();
    let here: Vec<_> = LESSONS.iter().filter(|l| page.contains(**l)).collect();
    assert_eq!(here, LESSONS[5..].iter().collect::<Vec<_>>());
    let drawer = pip.drawer(json!({}), Trust::Family).unwrap();
    for gone in &LESSONS[..5] {
        assert!(drawer.contains(gone), "{drawer}");
        assert!(pip.diary().contains(gone), "{}", pip.diary());
    }

    // Taken back, it stays, where it was.
    let id = id_of(&format!("- {}", LESSONS[1]));
    pip.drawer(json!({"take_back":id, "why":""}), Trust::Family)
        .unwrap();
    assert!(pip.page().find(LESSONS[1]) < pip.page().find("## Other"));
    pip.clock.advance(2 * DRAWER_MS);
    pip.try_all();
    assert!(pip.page().contains(LESSONS[1]), "{}", pip.page());
}

#[test]
fn it_comes_back_when_the_mistake_does() {
    let pip = Pip::new(&LESSONS);
    pip.model.needs.lock().unwrap().extend(&LESSONS[5..8]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap(), Heard::default());

    *pip.model.again.lock().unwrap() = LESSONS[2];
    pip.said("aa11", "that total is wrong again");
    let heard = pip.daemon.hear_of_mistakes().unwrap();
    assert_eq!((heard.back, heard.failed), (1, 0));
    let page = pip.page();
    assert_eq!(page.matches(LESSONS[2]).count(), 1, "{page}");
    assert!(page.find(LESSONS[2]) < page.find("## Other"), "{page}");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap(), Heard::default());

    // The same day's notes are about the same mistake. Once more on another day, and it says so.
    pip.said("bb22", "and the next total too");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 0);
    pip.clock.advance(2 * DAY_MS);
    pip.said("cc33", "wrong total again");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
    let page = pip.page();
    let says = format!(
        "{} (Not working: the mistake came back on 2026-12-27 and 2026-12-29.",
        LESSONS[2]
    );
    assert!(page.contains(&says), "{page}");
    assert!(!page.contains(LESSONS[0]), "{page}");
}

#[test]
fn a_lesson_about_deleting_never_goes() {
    let other = "Keep what the choir sang in spring, it can't be had again.";
    let pip = Pip::new(&[LESSONS[8], LESSONS[9], other]);
    let topic = r#"{"topic":"deleting","ruling_of":""}"#;
    pip.model.sorted.lock().unwrap().insert(other, topic);
    *pip.model.wrong.lock().unwrap() = LESSONS[8];
    let before = pip.page();
    pip.daemon.hear_of_mistakes().unwrap();
    pip.said("aa11", "I never said that");
    pip.daemon.hear_of_mistakes().unwrap();
    for _ in 0..2 {
        pip.try_all();
        pip.clock.advance(2 * DRAWER_MS);
    }
    let id = id_of(&format!("- {}", LESSONS[8]));
    let refused = pip.drawer(json!({"never_right":id,"why":"it is old"}), Trust::Family);
    assert!(refused.is_err());
    assert_eq!(pip.page(), before);
}

#[test]
fn a_replay_touches_nothing_real() {
    let pip = Pip::new(&LESSONS[..2]);
    let found = pip.daemon.try_a_lesson().unwrap().unwrap();
    assert_eq!(found.0, format!("- {}", LESSONS[0]));
    let asked = pip.model.asked.lock().unwrap();
    let played: Vec<_> = asked.iter().filter(|r| !r.system.is_empty()).collect();
    assert_eq!(played.len(), 2 * replay::REPLAYS);
    for request in &played {
        let system = system(request);
        assert!(!system.contains(LESSONS[0]) && system.contains(LESSONS[1]));
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].description, "The real one.");
    }
    let answer = &played[1].messages[2].content;
    assert!(
        matches!(answer.as_slice(), [ContentBlock::ToolResult { content, .. }] if content.contains("Written for the replay."))
    );
    assert_eq!(pip.calendar.0.load(Ordering::SeqCst), 0);
    let turns = (pip.daemon.arc_store().unwrap())
        .find_payload(
            "SELECT json_object('n', count(*)) FROM inbound_journal",
            &[],
        )
        .unwrap();
    assert_eq!(turns.unwrap()["n"], 0);
}

#[test]
fn a_model_judges_only_when_it_can() {
    for (can, gone) in [(true, true), (false, false)] {
        let pip = Pip::new(&LESSONS[..1]);
        *pip.model.by_model.lock().unwrap() = Some(can);
        pip.try_all();
        assert_eq!(!pip.page().contains(LESSONS[0]), gone);
        let played = pip.model.asked.lock().unwrap();
        assert_eq!(played.iter().any(|r| !r.system.is_empty()), can);
    }
}

#[test]
fn nothing_is_decided_while_the_model_cannot_be_asked() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.down.lock().unwrap() = true;
    *pip.model.again.lock().unwrap() = LESSONS[0];
    pip.said("aa11", "not that language");
    assert!(pip.daemon.try_a_lesson().is_err());
    assert!(pip.daemon.hear_of_mistakes().is_err());
    assert!(records(pip.root(), From::Tacit).is_empty());

    *pip.model.down.lock().unwrap() = false;
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
}

#[test]
fn one_persons_ruling_moves_to_the_note_about_them() {
    let ruling = "Nora wants her tea without sugar, she said so twice.";
    let both = "Nora and Kit want the window open during supper.";
    let pip = Pip::new(&[ruling, both]);
    let hers = r#"{"topic":"other","ruling_of":"Nora"}"#;
    pip.model.sorted.lock().unwrap().insert("Nora", hers);
    pip.daemon.try_a_lesson().unwrap();
    let note = std::fs::read_to_string(pip.root().join("desk/_record/notes/friend-nora.md"));
    assert!(note.unwrap().contains(ruling));
    assert!(!pip.page().contains(ruling));
    pip.try_all();
    let note = std::fs::read_to_string(pip.root().join("desk/_record/notes/friend-nora.md"));
    assert!(!note.unwrap().contains(both));
}

#[test]
fn a_lesson_that_was_never_right_goes_and_that_is_said() {
    let pip = Pip::new(&LESSONS[..3]);
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.wrong.lock().unwrap() = LESSONS[0];
    pip.said("aa11", "I never asked you that");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().wrong, 1);
    let input = json!({"never_right":LESSONS[1],"why":"Kit never said it"});
    assert!(pip.drawer(input, Trust::Friend).is_err());
    let input = json!({"never_right":format!("- {}", LESSONS[1]),"why":"Kit never said it"});
    pip.drawer(input, Trust::Family).unwrap();
    for gone in &LESSONS[..2] {
        assert!(!pip.page().contains(gone));
        assert!(pip.diary().contains("never right. ") && pip.diary().contains(gone));
    }
    assert!(pip.page().contains(LESSONS[2]));
}

#[test]
fn a_saved_remark_goes_without_its_words_being_told() {
    let pip = Pip::new(&[]);
    pip.said("aa11bb22cc33dd44", "write the plan as a list");
    pip.try_all();
    assert!(!Reviewed::of(pip.root()).shown("aa11bb22cc33dd44"));
    assert!(pip.diary().contains("[said aa11bb22cc33]"));
    assert!(!pip.diary().contains("as a list"));
    let listed = |trust| pip.drawer(json!({}), trust).unwrap();
    assert!(!listed(Trust::Family).contains("as a list"));
    assert!(listed(Trust::Own).contains("as a list"));
    pip.drawer(json!({"take_back":"aa11bb22cc33"}), Trust::Own)
        .unwrap();
    assert!(Reviewed::of(pip.root()).shown("aa11bb22cc33dd44"));
}

#[test]
fn a_page_is_read_by_the_paragraph_and_goes_back_together() {
    let page = "# Mine\n\nA first paragraph that is long enough\nand goes on here.\n\nThings to know about the boat house:\n- The first thing is that it floats.\n\n  It also leaks.\n- The second thing is that it sinks.\n\n```\n# not a heading at all, just some code\n\nmore of it\n```\n\n| a | table | with | many | cells |\n\n## Later\n\nDrop this line once owner/repo#12 merges, until then wait.\nShort one.\n";
    let found: Vec<_> = (paragraphs(page).into_iter()).map(|at| &page[at]).collect();
    assert_eq!(
        found,
        [
            "A first paragraph that is long enough\nand goes on here.",
            "- The first thing is that it floats.\n\n  It also leaks.",
            "- The second thing is that it sinks.",
            "```\n# not a heading at all, just some code\n\nmore of it\n```",
        ]
    );
    for page in [page.to_owned(), page.replace('\n', "\r\n")] {
        for at in paragraphs(&page) {
            let text = plain(&page[at.clone()]);
            let less = without(&page, &at);
            assert!(!less.replace('\r', "").contains("\n\n\n"), "{less:?}");
            let again = with(&less, &heading(&page, at.start), &text);
            assert_eq!(paragraphs(&again).len(), 4, "{again:?}");
            assert_eq!(
                heading(&again, place(&again, &id_of(&text)).unwrap().start),
                "# Mine"
            );
        }
    }
}
