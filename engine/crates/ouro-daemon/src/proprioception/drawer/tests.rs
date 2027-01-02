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
    answerable: Mutex<Option<bool>>,
    fair: Mutex<Option<bool>>,
    asked: Mutex<Vec<ModelRequest>>,
    down: Mutex<bool>,
    fail_confirmation: Mutex<bool>,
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
            return found
                .map_or(r#"{"topic":"other","needs_context":false}"#, |(_, a)| a)
                .into();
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
            return json!({
                "answerable":self.answerable.lock().unwrap().unwrap_or(true),
                "fair":self.fair.lock().unwrap().unwrap_or(true),
                "why":"The labels or context are insufficient."
            })
            .to_string();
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
        if *self.fail_confirmation.lock().unwrap()
            && serde_json::to_string(&req.messages)
                .unwrap()
                .contains("Does `new` say outright")
        {
            return Err(ModelError::Unavailable("confirmation down".into()));
        }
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
            "lasts":"always","until_ms":null,"at_ms":self.clock.now_ms(),"readers":["kit"],
            "applies":{"person":["kit"],"job":[],"tool":[],"words":[]}});
        let path = self.root().join(format!("state/lessons/{id}.json"));
        write(self.root(), &path, &body.to_string()).unwrap();
    }

    fn drawer(&self, input: Value, trust: Trust) -> Result<String, String> {
        let ctx = serde_json::from_value::<ToolContext>(json!({
            "bundle_id": "pip",
            "session_id": "cli:1",
            "trust": trust,
            "approved": false,
            "subagent_depth": 0,
            "action_key": null
        }))
        .unwrap();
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

    // A separate mistaken action counts even on the same day; reading it again does not.
    pip.said("bb22", "and the next total too");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
    assert!(pip.page().contains("Not working:"));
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
fn the_utc_to_denver_rule_stays_even_when_the_agent_would_guess_right() {
    let calendar = "The choir's calendar shows its times in UTC, so convert them to Denver time.";
    let pip = Pip::new(&[calendar]);
    *pip.model.answerable.lock().unwrap() = Some(false);
    pip.try_all();
    assert!(pip.page().contains(calendar));
    let requests = pip.model.asked.lock().unwrap();
    assert!(!requests.iter().any(|r| !r.system.is_empty()));
    let record = records(pip.root(), From::Tacit)
        .remove(&id_of(&format!("- {calendar}")))
        .unwrap();
    assert!(record.why.contains("fact or convention"));
}

#[test]
fn a_replay_cannot_replace_the_local_fact_in_a_lesson() {
    for verdict in [
        r#"{"topic":"other","needs_context":true}"#,
        r#"{"topic":"other"}"#,
    ] {
        let calendar =
            "The choir's calendar shows its times in UTC, so convert them to Denver time.";
        let pip = Pip::new(&[calendar]);
        pip.model.sorted.lock().unwrap().insert(calendar, verdict);
        *pip.model.answerable.lock().unwrap() = Some(true);
        pip.try_all();
        assert!(pip.page().contains(calendar));
        let requests = pip.model.asked.lock().unwrap();
        assert!(!requests.iter().any(|r| {
            !r.system.is_empty()
                || serde_json::to_string(&r.messages)
                    .unwrap()
                    .contains("Write one made-up moment")
        }));
    }
}

#[test]
fn a_bad_oracle_cannot_approve_a_lesson_removal() {
    let pip = Pip::new(&LESSONS[..1]);
    *pip.model.fair.lock().unwrap() = Some(false);
    pip.try_all();
    assert!(pip.page().contains(LESSONS[0]));
    let requests = pip.model.asked.lock().unwrap();
    assert!(!requests.iter().any(|r| !r.system.is_empty()));
    let checks: Vec<_> = requests
        .iter()
        .filter(|r| {
            serde_json::to_string(&r.messages)
                .unwrap()
                .contains("Somebody wrote a moment")
        })
        .collect();
    assert_eq!(checks.len(), replay::DRAFTS);
    let text = serde_json::to_string(&checks[0].messages).unwrap();
    assert!(text.contains("good:") && text.contains("bad:"));
}

#[test]
fn money_and_private_records_stay_even_when_declared_never_right() {
    for lesson in [
        "Put the total at the end of a list of costs, and check that it adds up.",
        "Keep confidential health records out of shared notes and replies.",
    ] {
        let pip = Pip::new(&[lesson]);
        pip.try_all();
        pip.daemon.hear_of_mistakes().unwrap();
        *pip.model.wrong.lock().unwrap() = lesson;
        pip.said("aa11", "This rule was never right.");
        assert_eq!(pip.daemon.hear_of_mistakes().unwrap().wrong, 0);
        let input = json!({"never_right":format!("- {lesson}"),"why":"This rule was never right."});
        assert!(pip.drawer(input, Trust::Family).is_err());
        assert!(pip.page().contains(lesson));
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
fn a_failed_replay_keeps_the_work_that_explains_its_verdict() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.model.needs.lock().unwrap().insert(LESSONS[0]);
    pip.try_all();
    let record = records(pip.root(), From::Tacit)
        .remove(&id_of(&format!("- {}", LESSONS[0])))
        .unwrap();
    assert!(record.why.contains("Replay 1"));
    assert!(record.why.contains("Moment 0"));
    assert!(record.why.contains("went wrong"));
    assert!(pip.page().contains(LESSONS[0]));
}

#[test]
fn a_lesson_that_was_never_right_goes_and_that_is_said() {
    let pip = Pip::new(&LESSONS[..3]);
    pip.model.needs.lock().unwrap().extend(&LESSONS[..3]);
    pip.try_all();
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
            "Short one.",
        ]
    );
    for page in [page.to_owned(), page.replace('\n', "\r\n")] {
        for at in paragraphs(&page) {
            let text = plain(&page[at.clone()]);
            let less = without(&page, &at);
            assert!(!less.replace('\r', "").contains("\n\n\n"), "{less:?}");
            let again = with(&less, &heading(&page, at.start), &text);
            assert_eq!(paragraphs(&again).len(), 5, "{again:?}");
            assert_eq!(
                heading(&again, place(&again, &id_of(&text)).unwrap().start),
                heading(&page, at.start)
            );
        }
    }
}

#[test]
fn a_wait_cannot_hide_the_lesson_after_its_continuation() {
    let wait = "Drop this line once owner/repo#12 merges, until then wait.\n  Keep this hold until then.\n";
    for wait in [wait.to_owned(), wait.replace('\n', "\r\n")] {
        let page = format!("{wait}Short one.\n");
        let found = paragraphs(&page);
        assert_eq!(found.len(), 1);
        assert_eq!(&page[found[0].clone()], "Short one.");
        assert_eq!(without(&page, &found[0]), wait);
    }
}

#[test]
fn protected_classifications_survive_every_removal_path() {
    for (lesson, topic) in [
        (
            "Ask Kit before shredding anything somebody else owns.",
            "deleting",
        ),
        (
            "Every subscription renewal needs the owner's approval.",
            "money",
        ),
        (
            "Medical histories belong solely to their original reader.",
            "secrets",
        ),
    ] {
        let pip = Pip::new(&[lesson]);
        let answer = match topic {
            "deleting" => r#"{"topic":"deleting"}"#,
            "money" => r#"{"topic":"money"}"#,
            _ => r#"{"topic":"secrets"}"#,
        };
        pip.model.sorted.lock().unwrap().insert(lesson, answer);
        pip.try_all();
        pip.daemon.hear_of_mistakes().unwrap();
        *pip.model.wrong.lock().unwrap() = lesson;
        pip.said("aa11", "This rule was never right.");
        assert_eq!(pip.daemon.hear_of_mistakes().unwrap().wrong, 0);
        let input = json!({"never_right":format!("- {lesson}"),"why":"This rule was never right."});
        assert!(pip.drawer(input, Trust::Family).is_err());
        assert!(pip.page().contains(lesson));
    }
}

#[test]
fn a_never_right_confirmation_is_retried_after_the_provider_returns() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.wrong.lock().unwrap() = LESSONS[0];
    pip.said("aa11", "I never asked you that.");
    *pip.model.fail_confirmation.lock().unwrap() = true;
    assert!(pip.daemon.hear_of_mistakes().is_err());
    assert!(pip.page().contains(LESSONS[0]));
    *pip.model.fail_confirmation.lock().unwrap() = false;
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().wrong, 1);
    assert!(!pip.page().contains(LESSONS[0]));
}

#[test]
fn a_diary_mistake_during_a_long_pause_brings_its_lesson_back() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.again.lock().unwrap() = LESSONS[0];
    pip.clock.advance(DAY_MS);
    DeskRecord::new(pip.root())
        .append(
            DeskKind::Diary,
            "2026-12-28",
            "- Corrected a wrong answer in the wrong language.",
        )
        .unwrap();
    pip.clock.advance(4 * DAY_MS);
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().back, 1);
    assert!(pip.page().contains(LESSONS[0]));
}

#[test]
fn a_short_ruling_moves_and_is_really_removed_when_never_right() {
    let ruling = "Nora takes tea without sugar.";
    let pip = Pip::new(&[ruling]);
    pip.model
        .sorted
        .lock()
        .unwrap()
        .insert("Nora", r#"{"topic":"other","ruling_of":"Nora"}"#);
    pip.try_all();
    let note = pip.root().join("desk/_record/notes/friend-nora.md");
    assert!(std::fs::read_to_string(&note).unwrap().contains(ruling));
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.wrong.lock().unwrap() = ruling;
    pip.said("aa11", "Nora never said this.");
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().wrong, 1);
    assert!(!std::fs::read_to_string(&note).unwrap().contains(ruling));
    assert!(pip.diary().contains("never right."));
}

#[test]
fn a_failed_diary_write_is_not_reported_as_success() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.model.needs.lock().unwrap().insert(LESSONS[0]);
    pip.try_all();
    std::fs::write(pip.root().join("desk/_record/diary"), "not a directory").unwrap();
    let result = pip.drawer(
        json!({"never_right":format!("- {}",LESSONS[0]),"why":"It was never right."}),
        Trust::Family,
    );
    assert!(
        result
            .unwrap_err()
            .contains("diary entry could not be written")
    );
}

#[test]
fn a_stale_review_does_not_overwrite_a_permanent_restoration() {
    let pip = Pip::new(&[]);
    pip.said("aa11bb22cc33", "Keep the plan as a list.");
    let lesson = said(pip.root(), NOON).pop().unwrap();
    let mut before = Record::of(&lesson, State::Kept, "kept", NOON);
    before.protected = Some(false);
    put(pip.root(), lesson.from, &lesson.id, &before).unwrap();
    pip.drawer(
        json!({"never_right":lesson.id,"why":"It was never right."}),
        Trust::Own,
    )
    .unwrap();
    pip.drawer(json!({"take_back":lesson.id}), Trust::Own)
        .unwrap();
    let review = Record::of(&lesson, State::Drawer, "five good replays", NOON);
    assert!(!apply_review(pip.root(), &lesson, &review, Some(&before)).unwrap());
    assert!(Reviewed::of(pip.root()).shown(&lesson.id));
    assert!(records(pip.root(), lesson.from)[&lesson.id].stays);
}

#[test]
fn a_fresh_review_cannot_republish_a_secret_after_its_copies_are_hidden() {
    #[derive(Debug)]
    struct Vault(Mutex<Option<String>>);
    impl ouro_sense_host::chat_secrets::ChatSecretVault for Vault {
        fn save(&self, _: &str, value: &str, _: &CancelToken) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(value.to_owned());
            Ok(())
        }

        fn read(&self, _: &str, _: &CancelToken) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    let secret = "fictional rose lantern";
    let text = format!("The guest's phrase is {secret}.");
    let pip = Pip::new(&[&text]);
    let lesson = in_tacit(pip.root()).pop().unwrap();
    let why = format!("{} {secret}", "x".repeat(replay::RECEIPT - 16));
    let mut review = Record::of(&lesson, State::Kept, &why, NOON);
    review.protected = Some(false);
    let store = pip.daemon.arc_store().unwrap();
    ouro_sense_host::chat_secrets::keep(
        &store,
        &SecretRedactor::new(),
        Some(&Vault(Mutex::new(None))),
        secret,
        &CancelToken::new(),
    )
    .unwrap();
    assert!(!pip.page().contains(secret));

    assert!(apply_review(pip.root(), &lesson, &review, None).unwrap());
    let path = From::Tacit
        .records(pip.root())
        .join(format!("{}.json", lesson.id));
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains(secret), "{saved}");
    assert!(!saved.contains("fictional rose"), "{saved}");
    assert!(saved.contains("[REDACTED:chat-secrets/"), "{saved}");

    bring_back(
        pip.root(),
        From::Tacit,
        &lesson.id,
        &mut review,
        "returned",
        NOON,
    )
    .unwrap();
    note_down(pip.root(), "nora", &lesson.text, NOON).unwrap();
    tell(
        pip.root(),
        NOON,
        From::Tacit,
        &lesson.id,
        &lesson.text,
        "returned:",
    )
    .unwrap();
    assert!(!pip.page().contains(secret));
    assert!(!pip.diary().contains(secret));
    let note =
        std::fs::read_to_string(pip.root().join("desk/_record/notes/friend-nora.md")).unwrap();
    assert!(!note.contains(secret), "{note}");
    assert!(!std::fs::read_to_string(path).unwrap().contains(secret));
}

#[test]
fn diary_announcements_are_finished_after_a_write_failure() {
    for never_right in [false, true] {
        let pip = Pip::new(&LESSONS[..1]);
        pip.try_all();
        pip.daemon.hear_of_mistakes().unwrap();
        let diary = pip.root().join("desk/_record/diary/2026-12-27.md");
        let original = std::fs::metadata(&diary).unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&diary, read_only).unwrap();
        if never_right {
            *pip.model.wrong.lock().unwrap() = LESSONS[0];
        } else {
            *pip.model.again.lock().unwrap() = LESSONS[0];
        }
        pip.said("aa11", "This correction concerns the lesson.");
        let failed = pip.daemon.hear_of_mistakes();
        std::fs::set_permissions(&diary, original).unwrap();
        assert!(failed.is_err());
        let record = records(pip.root(), From::Tacit)
            .remove(&id_of(&format!("- {}", LESSONS[0])))
            .unwrap();
        assert!(record.pending_diary.is_some());
        pip.daemon.hear_of_mistakes().unwrap();
        let what = if never_right {
            "dropped a lesson that was never right"
        } else {
            "took a lesson out of the drawer"
        };
        assert!(pip.diary().contains(what));
        let record = records(pip.root(), From::Tacit)
            .remove(&id_of(&format!("- {}", LESSONS[0])))
            .unwrap();
        assert!(record.pending_diary.is_none());
    }
}

#[test]
fn the_mistakes_date_not_the_resume_date_controls_restoration() {
    for (happened, resumed, back) in [(89, 91, true), (91, 92, false)] {
        let pip = Pip::new(&LESSONS[..1]);
        pip.try_all();
        pip.daemon.hear_of_mistakes().unwrap();
        *pip.model.again.lock().unwrap() = LESSONS[0];
        pip.clock.advance(happened * DAY_MS);
        let day = day_from_ms(pip.clock.now_ms());
        DeskRecord::new(pip.root())
            .append(DeskKind::Diary, &day, "- Corrected the language.")
            .unwrap();
        pip.clock.advance((resumed - happened) * DAY_MS);
        assert_eq!(
            pip.daemon.hear_of_mistakes().unwrap().back,
            usize::from(back)
        );
        assert_eq!(pip.page().contains(LESSONS[0]), back);
    }
}

#[test]
fn identical_short_diary_corrections_on_different_days_are_distinct() {
    let pip = Pip::new(&LESSONS[4..5]);
    pip.model.needs.lock().unwrap().insert(LESSONS[4]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.again.lock().unwrap() = LESSONS[4];
    for _ in 0..2 {
        pip.clock.advance(DAY_MS);
        let day = day_from_ms(pip.clock.now_ms());
        DeskRecord::new(pip.root())
            .append(DeskKind::Diary, &day, "- Corrected Maren's spelling.")
            .unwrap();
        assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
    }
    assert!(pip.page().contains("Not working:"));
}

#[test]
fn a_ruling_already_in_notes_can_be_taken_back_or_disproved() {
    let ruling = "Nora takes tea without sugar.";
    for wrong in [false, true] {
        let pip = Pip::new(&[ruling]);
        let before = format!("- 2026-12-26: {ruling}\n- 2026-12-26: Nora likes a blue mug.");
        DeskRecord::new(pip.root())
            .append(DeskKind::Notes, "friend-nora", &before)
            .unwrap();
        pip.model
            .sorted
            .lock()
            .unwrap()
            .insert("Nora", r#"{"topic":"other","ruling_of":"Nora"}"#);
        pip.try_all();
        let path = pip.root().join("desk/_record/notes/friend-nora.md");
        assert_eq!(
            std::fs::read_to_string(&path)
                .unwrap()
                .matches(ruling)
                .count(),
            1
        );
        let id = id_of(&format!("- {ruling}"));
        let input = if wrong {
            json!({"never_right":id,"why":"Nora never said this."})
        } else {
            json!({"take_back":id})
        };
        pip.drawer(input, Trust::Own).unwrap();
        let note = std::fs::read_to_string(path).unwrap();
        assert!(!note.contains(ruling));
        assert!(note.contains("Nora likes a blue mug."));
        assert_eq!(pip.page().contains(ruling), !wrong);
        assert!(
            pip.diary()
                .contains(if wrong { "never right." } else { "took back" })
        );
    }
}

#[test]
fn a_taken_back_ruling_is_not_left_in_the_persons_note() {
    let ruling = "Nora takes tea without sugar.";
    let pip = Pip::new(&[ruling]);
    pip.model
        .sorted
        .lock()
        .unwrap()
        .insert("Nora", r#"{"topic":"other","ruling_of":"Nora"}"#);
    pip.try_all();
    let id = id_of(&format!("- {ruling}"));
    pip.drawer(json!({"take_back":id}), Trust::Own).unwrap();
    assert!(pip.page().contains(ruling));
    let note = pip.root().join("desk/_record/notes/friend-nora.md");
    assert!(!std::fs::read_to_string(&note).unwrap().contains(ruling));
    pip.drawer(
        json!({"never_right":id,"why":"Nora never said this."}),
        Trust::Own,
    )
    .unwrap();
    assert!(!pip.page().contains(ruling));
    assert!(!std::fs::read_to_string(&note).unwrap().contains(ruling));
}

#[test]
fn multiline_rulings_can_be_taken_back_or_declared_never_right() {
    let ruling = "Nora takes tea without sugar.\nShe wants it before supper.";
    for wrong in [false, true] {
        let pip = Pip::new(&[ruling]);
        pip.model
            .sorted
            .lock()
            .unwrap()
            .insert("Nora", r#"{"topic":"other","ruling_of":"Nora"}"#);
        pip.try_all();
        let id = id_of(&format!("- {ruling}"));
        let input = if wrong {
            json!({"never_right":id,"why":"Nora never said this."})
        } else {
            json!({"take_back":id})
        };
        pip.drawer(input, Trust::Own).unwrap();
        let note =
            std::fs::read_to_string(pip.root().join("desk/_record/notes/friend-nora.md")).unwrap();
        assert!(!note.contains(ruling));
        assert_eq!(pip.page().contains(ruling), !wrong);
    }
}

#[test]
fn an_expired_correction_still_restores_a_lesson_missed_within_the_window() {
    let pip = Pip::new(&LESSONS[..1]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.again.lock().unwrap() = LESSONS[0];
    pip.clock.advance(89 * DAY_MS);
    pip.said("aa11", "The language was wrong again.");
    let path = pip.root().join("state/lessons/aa11.json");
    let mut remark: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    remark["until_ms"] = json!(NOON + 90 * DAY_MS);
    write(pip.root(), &path, &remark.to_string()).unwrap();
    pip.clock.advance(2 * DAY_MS);
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().back, 1);
    assert!(pip.page().contains(LESSONS[0]));
}

#[test]
fn identical_diary_corrections_for_two_mistakes_on_one_day_both_count() {
    let pip = Pip::new(&LESSONS[4..5]);
    pip.model.needs.lock().unwrap().insert(LESSONS[4]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.again.lock().unwrap() = LESSONS[4];
    for _ in 0..2 {
        DeskRecord::new(pip.root())
            .append(
                DeskKind::Diary,
                "2026-12-27",
                "- Corrected Maren's spelling.",
            )
            .unwrap();
        assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
    }
    assert!(pip.page().contains("Not working:"));
}

#[test]
fn a_previously_counted_diary_line_is_not_counted_again() {
    let pip = Pip::new(&LESSONS[4..5]);
    pip.model.needs.lock().unwrap().insert(LESSONS[4]);
    pip.try_all();
    pip.daemon.hear_of_mistakes().unwrap();
    *pip.model.again.lock().unwrap() = LESSONS[4];
    let line = "- Corrected Maren's spelling.";
    DeskRecord::new(pip.root())
        .append(DeskKind::Diary, "2026-12-27", line)
        .unwrap();
    let old_id = format!("diary 2026-12-27 {}", id_of(line));
    let mut news: News = read(&News::path(pip.root())).unwrap();
    news.seen.insert(old_id.clone());
    save(pip.root(), &News::path(pip.root()), &news).unwrap();
    let id = id_of(&format!("- {}", LESSONS[4]));
    let mut record = records(pip.root(), From::Tacit).remove(&id).unwrap();
    record.came_back.push(NOON);
    record.recurrence_ids.insert(old_id);
    record.stays = true;
    put(pip.root(), From::Tacit, &id, &record).unwrap();
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 0);
    assert!(!pip.page().contains("Not working:"));
    DeskRecord::new(pip.root())
        .append(DeskKind::Diary, "2026-12-27", line)
        .unwrap();
    assert_eq!(pip.daemon.hear_of_mistakes().unwrap().failed, 1);
    assert!(pip.page().contains("Not working:"));
}
