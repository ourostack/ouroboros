//! A turn that answers someone on a chat tells the model, under each batch of tool results, how
//! long they have waited and when it last wrote to them. Nothing is held or refused: every call
//! runs as the model asked.

use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_core::waiting::{NOT_SENT, Wait, Waiting};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Each scripted step moves the clock to its time (ms since the turn started) before replying.
struct Steps {
    clock: Arc<ManualClock>,
    /// When they send each message that joins the turn, during the step after it.
    heard: Mutex<VecDeque<u64>>,
    steps: Mutex<VecDeque<(u64, Vec<ModelEvent>)>>,
}

impl ModelExecutor for Steps {
    fn complete(&self, _: &ModelRequest, turn: &CancelToken) -> Result<ModelStream, ModelError> {
        let (at, events) = self.steps.lock().unwrap().pop_front().unwrap();
        let now = self.clock.now_ms();
        self.clock.advance(at.saturating_sub(now));
        let mut heard = self.heard.lock().unwrap();
        while let Some(sent) = heard.pop_front_if(|sent| *sent <= at) {
            turn.steer_said("and this", Vec::new(), sent);
        }
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// `send_message` (fails when its input says `fail`) and `shell`; logs every call that ran.
#[derive(Default)]
struct Tools {
    ran: Mutex<Vec<String>>,
}

impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("send_message", "send", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("shell", "run", json!({})).with_effect(Effect::Write, false),
            ToolDescriptor::new("rest", "stay quiet", json!({})),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.ran.lock().unwrap().push(call.id.clone());
        if call.input["fail"] == true {
            ToolOutcome::error("sense disconnected")
        } else {
            ToolOutcome::ok("ok")
        }
    }
}

fn ari(streams: bool) -> Waiting {
    Waiting {
        who: Some("Ari".into()),
        wait: Wait::since(0),
        sense: "teams".into(),
        conversation_id: "c1".into(),
        thread: None,
        streams,
        wrote: false,
        word_within: None,
    }
}

/// Runs a turn from clock 0 and returns its history and the calls that ran.
fn run(
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
) -> (Vec<Message>, Vec<String>) {
    run_hearing(waiting, streaming, steps, &[])
}

/// [`run`], while they send more messages at the times in `heard`.
fn run_hearing(
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
) -> (Vec<Message>, Vec<String>) {
    let rests = |event: &ModelEvent| matches!(event, ModelEvent::Block(ContentBlock::ToolUse { name, .. }) if name == "rest");
    let rest_enabled = steps.iter().any(|(_, events)| events.iter().any(rests));
    let clock = Arc::new(ManualClock::new(0));
    let model = Steps {
        clock: Arc::clone(&clock),
        heard: Mutex::new(heard.iter().copied().collect()),
        steps: Mutex::new(steps.into()),
    };
    let tools = Tools::default();
    let (hooks, policy, approvals, sink) = (
        Hooks::empty(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
        MemorySink::default(),
    );
    let (redactor, rng, cancel) = (SecretRedactor::new(), SeqRng::default(), CancelToken::new());
    let deps = TurnDeps {
        model: &model,
        tools: &tools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: clock.as_ref(),
        rng: &rng,
        cancel: &cancel,
    };
    let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
    cfg.waiting = waiting;
    cfg.rest_enabled = rest_enabled;
    let mut history = Vec::new();
    let out = if streaming {
        run_turn_streaming(
            &deps,
            &cfg,
            &mut history,
            Message::user_text("go"),
            &mut |_| {},
        )
    } else {
        run_turn(&deps, &cfg, &mut history, Message::user_text("go"))
    }
    .unwrap();
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    let ran = tools.ran.lock().unwrap().clone();
    (history, ran)
}

fn calls(text: &str, list: &[(&str, &str, Value)]) -> Vec<ModelEvent> {
    let mut events = Vec::new();
    if !text.is_empty() {
        events.push(ModelEvent::TextDelta(text.into()));
    }
    for (id, name, input) in list {
        events.push(ModelEvent::Block(ContentBlock::tool_use(
            *id,
            *name,
            input.clone(),
        )));
    }
    events.push(ModelEvent::Stop(StopReason::ToolUse));
    events
}

fn word(id: &str, fail: bool) -> (&str, &'static str, Value) {
    (
        id,
        "send_message",
        json!({"sense": "teams", "conversation_id": "c1", "text": "on it", "fail": fail}),
    )
}

fn shell(id: &str) -> (&str, &'static str, Value) {
    (id, "shell", json!({"cmd": "ls"}))
}

fn done() -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta("done".into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

/// The waiting line under each batch of tool results, in order.
fn lines(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } if text.starts_with("[Ari ") => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn each_batch_says_how_long_they_have_waited_and_nothing_is_held() {
    let (history, ran) = run(
        Some(ari(false)),
        false,
        vec![
            (20_000, calls("", &[shell("s1")])),
            (30_000, calls("", &[word("w1", false), shell("s2")])),
            (90_000, calls("", &[shell("s3")])),
            (95_000, says("NO_REPLY")),
        ],
    );
    assert_eq!(ran, ["s1", "w1", "s2", "s3"]);
    assert_eq!(
        lines(&history),
        [
            "[Ari has waited 20 s for your reply; you have not written to them yet this turn.]",
            "[Ari has waited 30 s for your reply; you last wrote to them 0 s ago. Only send_message reaches them now, so send anything more with it, then call rest.]",
            "[Ari has waited 90 s for your reply; you last wrote to them 60 s ago. Only send_message reaches them now, so send anything more with it, then call rest.]",
        ]
    );
}

/// The wait of a message already answered went on counting when another came (ouroboros#3554).
#[test]
fn the_wait_counts_from_the_oldest_message_it_has_not_written_back_to() {
    const MIN: u64 = 60_000;
    let waits = |first: (&str, &'static str, Value), heard: &[u64]| {
        let steps = vec![
            (MIN, calls("", &[first])),
            (5 * MIN, calls("", &[shell("s1")])),
            (6 * MIN, calls("", &[shell("s2")])),
            (7 * MIN, says("NO_REPLY")),
        ];
        let (history, _) = run_hearing(Some(ari(false)), false, steps, heard);
        let lines = lines(&history);
        let waited = lines.iter().map(|line| line.split(" for ").next().unwrap());
        waited.map(str::to_string).collect::<Vec<_>>()
    };
    let min = |min: u64| format!("[Ari has waited {min} min");
    let sec = |sec: u64| format!("[Ari has waited {sec} s");
    // Answered, then two more came: the older of those.
    assert_eq!(
        waits(word("w", false), &[4 * MIN, 5 * MIN]),
        [sec(60), min(5), min(2)]
    );
    // One it had not read when it wrote is not answered.
    assert_eq!(
        waits(word("w", false), &[30_000]),
        [sec(60), min(4), min(5)]
    );
    // No word yet, or nothing new since the word: the message the turn opened with.
    assert_eq!(waits(shell("s0"), &[4 * MIN]), [sec(60), min(5), min(6)]);
    assert_eq!(waits(word("w", false), &[]), [sec(60), min(5), min(6)]);
}

/// The answer to a lone question in a thread went to the main chat after a lookup (ouroboros#4501).
#[test]
fn each_batch_says_where_a_lone_threaded_message_is_answered() {
    let told = |thread: Option<&str>, heard: &[u64]| {
        let waiting = Waiting {
            thread: thread.map(str::to_string),
            ..ari(false)
        };
        let steps = vec![
            (10_000, calls("", &[shell("s1")])),
            (20_000, calls("", &[word("w1", false)])),
            (40_000, calls("", &[shell("s2")])),
            (50_000, calls("", &[shell("s3")])),
            (60_000, says("NO_REPLY")),
        ];
        let (history, _) = run_hearing(Some(waiting), false, steps, heard);
        let lines = lines(&history);
        let told = lines.iter().map(|l| l.contains("in_reply_to \"m-7\""));
        told.collect::<Vec<_>>()
    };
    assert_eq!(told(Some("m-7"), &[]), [true; 4]);
    assert_eq!(told(None, &[]), [false; 4]);
    // One that joins, after the third batch here, may be from the main chat, so the thread is no longer the answer's place.
    assert_eq!(told(Some("m-7"), &[30_000]), [true, true, true, false]);
}

#[test]
fn a_message_that_failed_to_send_is_not_a_word() {
    let (history, ran) = run(
        Some(ari(false)),
        false,
        vec![(20_000, calls("", &[word("w1", true)])), (25_000, done())],
    );
    assert_eq!(ran, ["w1"]);
    assert_eq!(
        lines(&history),
        ["[Ari has waited 20 s for your reply; you have not written to them yet this turn.]"]
    );
}

#[test]
fn streamed_text_is_a_word_only_where_it_reaches_them_live() {
    let steps = || {
        vec![
            (20_000, calls("Looking now.", &[shell("s1")])),
            (25_000, done()),
        ]
    };
    let (live, _) = run(Some(ari(true)), true, steps());
    assert_eq!(
        lines(&live),
        ["[Ari has waited 20 s for your reply; you last wrote to them 0 s ago.]"]
    );
    let (not_live, _) = run(Some(ari(false)), true, steps());
    assert_eq!(
        lines(&not_live),
        ["[Ari has waited 20 s for your reply; you have not written to them yet this turn.]"]
    );
}

#[test]
fn a_turn_no_one_is_waiting_on_gets_no_line() {
    let (history, ran) = run(
        None,
        false,
        vec![(20_000, calls("", &[shell("s1")])), (25_000, done())],
    );
    assert_eq!(ran, ["s1"]);
    assert!(lines(&history).is_empty());
}

/// The assistant's words and the notes handing them back, in order.
fn handed(history: &[Message]) -> Vec<String> {
    let text = history.iter().skip(1).map(Message::text);
    text.filter(|t| !t.is_empty() && !t.starts_with("[Ari "))
        .collect()
}

fn says(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

#[test]
fn an_answer_after_a_word_is_handed_back_so_it_is_sent_and_not_lost() {
    let (history, ran) = run(
        Some(ari(false)),
        false,
        vec![
            (1_000, calls("", &[word("ack", false)])),
            (2_000, says("Your flight is at 4.")),
            (3_000, calls("", &[word("answer", false)])),
            // A second unsent text, after more was sent, is handed back too.
            (4_000, says("And check-in opens at 1.")),
            (5_000, says("NO_REPLY")),
        ],
    );
    assert_eq!(ran, ["ack", "answer"]);
    assert_eq!(
        handed(&history),
        [
            "Your flight is at 4.",
            NOT_SENT,
            "And check-in opens at 1.",
            NOT_SENT,
            "NO_REPLY"
        ]
    );
}

#[test]
fn a_send_named_by_session_id_reaches_the_same_chat() {
    let send = |conversation: &str| ToolCall {
        id: "s".into(),
        name: "send_message".into(),
        input: json!({"sense": "teams", "conversation_id": conversation, "text": "hi"}),
    };
    assert!(ari(false).reaches_them(&send("c1")));
    assert!(ari(false).reaches_them(&send("teams:c1")));
    assert!(!ari(false).reaches_them(&send("teams:c2")));
    assert!(!ari(false).reaches_them(&send("imessage:c1")));
}

#[test]
fn a_text_that_is_all_there_is_or_repeats_after_the_note_ends_the_turn() {
    // Nothing was sent, so the text is the reply.
    let (history, _) = run(Some(ari(false)), false, vec![(1_000, says("4."))]);
    assert_eq!(handed(&history), ["4."]);
    let failed = vec![(1_000, calls("", &[word("w", true)])), (2_000, says("4."))];
    let (history, _) = run(Some(ari(false)), false, failed);
    assert_eq!(handed(&history), ["4."]);
    // Told once and still only text: the turn ends rather than going round.
    let resumed = Waiting {
        who: None,
        wrote: true,
        ..ari(false)
    };
    let stubborn = vec![(1_000, says("4.")), (2_000, says("As I said."))];
    let (history, _) = run(Some(resumed), false, stubborn);
    assert_eq!(handed(&history), ["4.", NOT_SENT, "As I said."]);
    // Also when that answer itself was cut.
    let resumed = Waiting {
        who: None,
        wrote: true,
        ..ari(false)
    };
    let cut = vec![
        ModelEvent::TextDelta("As I ".into()),
        ModelEvent::Stop(StopReason::MaxTokens),
    ];
    let steps = vec![(1_000, says("4.")), (2_000, cut), (3_000, says("said."))];
    let (history, _) = run(Some(resumed), false, steps);
    assert_eq!(handed(&history).last().unwrap(), "said.");
}

#[test]
fn a_cut_off_text_that_goes_nowhere_is_finished_and_then_handed_back() {
    let cut = vec![
        ModelEvent::TextDelta("Your flight ".into()),
        ModelEvent::Stop(StopReason::MaxTokens),
    ];
    let steps = vec![
        (1_000, calls("", &[word("ack", false)])),
        (2_000, cut),
        (3_000, says("is at 4.")),
        (4_000, says("NO_REPLY")),
    ];
    let (history, _) = run(Some(ari(false)), false, steps);
    let handed = handed(&history);
    assert!(handed[1].starts_with("[harness: cut off]"), "{handed:?}");
    assert_eq!(handed[2..], ["is at 4.", NOT_SENT, "NO_REPLY"]);
}

/// Resting sends nothing, so an answer written beside it used to be lost, and nobody knew.
#[test]
fn words_beside_a_rest_are_handed_back_once_so_an_answer_is_sent_and_not_lost() {
    let rest = |id: &'static str| (id, "rest", json!({}));
    let group = || Waiting {
        who: None,
        ..ari(false)
    };
    for waiting in [ari(false), group()] {
        let steps = vec![
            (1_000, calls("Your flight is at 4.", &[rest("lost")])),
            (2_000, calls("", &[word("answer", false)])),
            (3_000, calls("", &[rest("done")])),
        ];
        let (history, ran) = run(Some(waiting), false, steps);
        assert_eq!(ran, ["answer", "done"]);
        let told = history.iter().flat_map(|m| &m.content).any(|b| {
            matches!(b, ContentBlock::ToolResult { tool_use_id, content, is_error: true, .. }
                if tool_use_id == "lost" && content.contains("reached nobody"))
        });
        assert!(told, "{history:?}");
    }
    // A note to itself, written again: the turn ends rather than going round.
    let notes = vec![
        (1_000, calls("Nothing to add.", &[rest("first")])),
        (2_000, calls("Still nothing.", &[rest("second")])),
    ];
    assert_eq!(run(Some(group()), false, notes).1, ["second"]);
}

/// A `rest` skipped for another reason says it too, and that is what counts as handing back.
#[test]
fn words_beside_a_rest_that_waits_for_something_else_are_handed_back_too() {
    let rest = |id: &'static str, input: Value| (id, "rest", input);
    let told = |history: &[Message], id: &str| -> String {
        let blocks = history.iter().flat_map(|m| &m.content);
        let mut found = blocks.filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error: true,
                ..
            } if tool_use_id == id => Some(content.clone()),
            _ => None,
        });
        found.next().unwrap_or_default()
    };
    // A call beside it failed.
    let steps = vec![
        (
            1_000,
            calls("It is at 4.", &[word("w", true), rest("r1", json!({}))]),
        ),
        (2_000, calls("", &[rest("done", json!({}))])),
    ];
    let (history, ran) = run(Some(ari(false)), false, steps);
    assert_eq!(ran, ["w", "done"]);
    let why = told(&history, "r1");
    assert!(
        why.contains("failed") && why.contains("reached nobody"),
        "{why}"
    );
    // A model that fills in every field hasn't hung up.
    let blank = json!({"hang_up": " ", "hang_up_silently": false});
    let steps = vec![
        (1_000, calls("It is at 4.", &[rest("r1", blank)])),
        (2_000, calls("", &[rest("done", json!({}))])),
    ];
    let (history, ran) = run(Some(ari(false)), false, steps);
    assert_eq!(ran, ["done"]);
    assert!(told(&history, "r1").contains("as your reply"));
    // The answer went out in the same step.
    let steps = vec![
        (
            1_000,
            calls("Told them.", &[word("w", false), rest("r1", json!({}))]),
        ),
        (2_000, calls("", &[rest("done", json!({}))])),
    ];
    let (history, ran) = run(Some(ari(false)), false, steps);
    assert_eq!(ran, ["w", "done"]);
    assert!(told(&history, "r1").contains("only that with send_message"));
    // It already wrote there, so a reply would go nowhere.
    let steps = vec![
        (1_000, calls("", &[word("ack", false)])),
        (2_000, calls("Told them.", &[rest("r1", json!({}))])),
        (3_000, calls("", &[rest("done", json!({}))])),
    ];
    let (history, ran) = run(Some(ari(false)), false, steps);
    assert_eq!(ran, ["ack", "done"]);
    assert!(told(&history, "r1").contains("only that with send_message"));
}

#[test]
fn a_rest_ends_the_turn_at_once_when_its_words_are_not_lost() {
    let steps = |input: Value| vec![(1_000, calls("Bye for now.", &[("r", "rest", input)]))];
    // They saw it as it was written.
    assert_eq!(run(Some(ari(true)), true, steps(json!({}))).1, ["r"]);
    // The turn answers nobody.
    assert_eq!(run(None, false, steps(json!({}))).1, ["r"]);
    // It hangs up a phone call.
    for input in [
        json!({"hang_up": "Bye!"}),
        json!({"hang_up_silently": true}),
    ] {
        assert_eq!(run(Some(ari(false)), false, steps(input)).1, ["r"]);
    }
}

/// One answer of [`Thinker`].
enum Answer {
    /// Thinks, saying nothing, until it is let go. A request with no limit gets the next answer.
    Silence,
    Says(Vec<ModelEvent>),
    /// The same, while they send another message.
    SaysAsTheyWrite(Vec<ModelEvent>),
}
use Answer::{Says, SaysAsTheyWrite, Silence};

/// A model on real time, which answers the request for a first word apart from the turn's others.
struct Thinker {
    words: Mutex<VecDeque<Answer>>,
    steps: Mutex<VecDeque<Answer>>,
    /// Each answered request: whether it asked for a word, and its effort.
    answered: Mutex<Vec<(bool, Option<Effort>)>>,
    words_so_far: Arc<Words>,
}

/// How many words the model has been asked for, and how many it has begun.
#[derive(Default)]
struct Words {
    asked: AtomicUsize,
    begun: AtomicUsize,
}

const ASKED: &str = "you haven't written to them since they wrote";

impl ModelExecutor for Thinker {
    fn complete(&self, req: &ModelRequest, turn: &CancelToken) -> Result<ModelStream, ModelError> {
        let asked = req.messages.last().unwrap().text().contains(ASKED);
        let answers = if asked { &self.words } else { &self.steps };
        let next = || answers.lock().unwrap().pop_front().unwrap();
        if asked {
            self.words_so_far.asked.fetch_add(1, Ordering::SeqCst);
        }
        let mut answer = next();
        if matches!(answer, Silence) {
            while turn.is_timed() && !turn.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if turn.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            answer = next();
        }
        let events = match answer {
            Says(events) => events,
            SaysAsTheyWrite(events) => {
                turn.steer_said("and this", Vec::new(), 1);
                events
            }
            Silence => panic!("two silences in a row"),
        };
        self.answered.lock().unwrap().push((asked, req.effort));
        let (turn, words) = (turn.clone(), Arc::clone(&self.words_so_far));
        Ok(Box::new(events.into_iter().enumerate().map(
            move |(i, event)| {
                // The turn has its first event by now, so nothing may cut the rest off.
                assert!(i == 0 || !turn.is_timed(), "cut off once it had begun");
                if asked && i == 1 {
                    words.begun.fetch_add(1, Ordering::SeqCst);
                }
                Ok(event)
            },
        )))
    }
}

/// `send_message`, `shell`, `set_effort`, `pay`, which needs approval, and `rest`; keeps each call
/// but the last's. A [`slow`] `shell` runs until the model has been asked for a word or begun one.
#[derive(Default)]
struct Kept(Mutex<Vec<(String, Value)>>, Arc<Words>);

impl ToolExecutor for Kept {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name: &str| {
            ToolDescriptor::new(name, "does it", json!({})).with_effect(Effect::Write, false)
        };
        let mut tools: Vec<_> = ["send_message", "set_effort", "shell", "rest"]
            .map(tool)
            .into();
        tools.push(
            ToolDescriptor::new("pay", "pays", json!({})).with_effect(Effect::Consequential, true),
        );
        tools
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        if call.name == "rest" {
            return ToolOutcome::ok("rested");
        }
        let kept = (call.name.clone(), call.input.clone());
        self.0.lock().unwrap().push(kept);
        let until = match call.input["until"].as_str() {
            Some("asked") => Some(&self.1.asked),
            Some("begun") => Some(&self.1.begun),
            _ => None,
        };
        let started = Instant::now();
        while until.is_some_and(|words| words.load(Ordering::SeqCst) == 0) {
            assert!(started.elapsed() < LATER, "no word while the call ran");
            std::thread::sleep(Duration::from_millis(1));
        }
        if call.name == "set_effort" {
            return ToolOutcome::ok(ouro_core::effort::effort_set(Effort::Max, true));
        }
        ToolOutcome::ok("ok")
    }
}

struct Ran {
    history: Vec<Message>,
    calls: Vec<(String, Value)>,
    answered: Vec<(bool, Option<Effort>)>,
    /// What was shown as it was written.
    shown: String,
}

/// Runs a turn whose first word is due after `within`.
fn speak(waiting: Waiting, within: Duration, words: Vec<Answer>, steps: Vec<Answer>) -> Ran {
    let streams = waiting.streams;
    let model = Thinker {
        words: Mutex::new(words.into()),
        steps: Mutex::new(steps.into()),
        answered: Mutex::default(),
        words_so_far: Arc::default(),
    };
    let tools = Kept(Mutex::default(), Arc::clone(&model.words_so_far));
    let (hooks, policy, approvals, sink) = (
        Hooks::empty(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
        MemorySink::default(),
    );
    let (redactor, rng, cancel) = (SecretRedactor::new(), SeqRng::default(), CancelToken::new());
    let clock = ManualClock::new(0);
    let deps = TurnDeps {
        model: &model,
        tools: &tools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };
    let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
    cfg.effort = Some(Effort::High);
    cfg.rest_enabled = true;
    cfg.waiting = Some(Waiting {
        word_within: Some(within),
        ..waiting
    });
    let (mut history, mut shown) = (Vec::new(), String::new());
    let go = Message::user_text("When is my train?");
    let out = if streams {
        run_turn_streaming(&deps, &cfg, &mut history, go, &mut |text| shown += text)
    } else {
        run_turn(&deps, &cfg, &mut history, go)
    };
    if let TurnOutcome::AwaitingApproval(cp) = out.unwrap() {
        let yes = ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            approved: true,
            actor_trust: Trust::Own,
        };
        resume_turn(&deps, &cfg, &mut history, &yes).unwrap();
    }
    assert!(
        model.words.lock().unwrap().is_empty(),
        "a word wasn't asked for"
    );
    assert!(
        model.steps.lock().unwrap().is_empty(),
        "the turn ended early"
    );
    Ran {
        history,
        calls: tools.0.into_inner().unwrap(),
        answered: model.answered.into_inner().unwrap(),
        shown,
    }
}

fn rest() -> Vec<ModelEvent> {
    calls("", &[("r", "rest", json!({"reason": "answered"}))])
}

fn names(ran: &Ran) -> Vec<&str> {
    ran.calls.iter().map(|(name, _)| name.as_str()).collect()
}

const SOON: Duration = Duration::from_millis(20);
const LATER: Duration = Duration::from_secs(600);
const WORD: (bool, Option<Effort>) = (true, Some(Effort::Low));
const STEP: (bool, Option<Effort>) = (false, Some(Effort::High));

#[test]
fn a_model_that_thinks_on_in_silence_is_asked_for_a_word_and_then_goes_on() {
    let waiting = Waiting {
        thread: Some("m-7".into()),
        ..ari(false)
    };
    let ran = speak(
        waiting,
        SOON,
        vec![Says(says("Checking the timetable."))],
        vec![Silence, Says(calls("", &[shell("s1")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["send_message", "shell"]);
    let sent = &ran.calls[0].1;
    assert_eq!(
        [
            &sent["sense"],
            &sent["conversation_id"],
            &sent["text"],
            &sent["in_reply_to"]
        ],
        ["teams", "c1", "Checking the timetable.", "m-7"]
    );
    // Only the word is written with little thought.
    assert_eq!(ran.answered, [WORD, STEP, STEP]);
    assert!(!ran.history.iter().any(|m| m.text().contains(ASKED)));
}

#[test]
fn an_answer_that_comes_quickly_is_all_they_get() {
    for streams in [false, true] {
        let ran = speak(ari(streams), LATER, vec![], vec![Says(says("At 4."))]);
        assert_eq!(ran.history.last().unwrap().text(), "At 4.");
        assert_eq!(ran.history.len(), 2);
        assert_eq!(ran.answered, [STEP]);
    }
}

#[test]
fn a_call_that_has_begun_is_not_cut_off() {
    let ran = speak(
        ari(false),
        LATER,
        vec![],
        vec![Says(calls("", &[shell("s1")])), Says(says("At 4."))],
    );
    assert_eq!(names(&ran), ["shell"]);
}

#[test]
fn where_text_shows_as_it_is_written_the_word_is_plain_text() {
    let ran = speak(
        ari(true),
        SOON,
        vec![Says(says("Checking the timetable."))],
        vec![
            Silence,
            Says(calls("", &[shell("s1")])),
            Says(says("At 4.")),
        ],
    );
    assert_eq!(names(&ran), ["shell"]);
    let said: Vec<_> = (ran.history.iter())
        .filter(|m| m.role == Role::Assistant && !m.text().is_empty())
        .map(Message::text)
        .collect();
    assert_eq!(said, ["Checking the timetable.", "At 4."]);
    assert_eq!(
        lines(&ran.history)[0],
        "[Ari has waited 0 s for your reply; you last wrote to them 0 s ago. What you just wrote has reached them. If it was the whole answer, call rest; if not, go on and end with the answer.]"
    );
}

#[test]
fn a_word_that_never_comes_is_asked_for_twice_at_most() {
    let blank = || vec![ModelEvent::Stop(StopReason::EndTurn)];
    let ran = speak(
        ari(false),
        Duration::ZERO,
        vec![Says(blank()), Says(blank())],
        vec![Says(says("At 4."))],
    );
    assert_eq!(ran.answered, [WORD, WORD, STEP]);
    assert_eq!(ran.history.len(), 2);
}

#[test]
fn a_message_that_comes_after_the_word_gets_one_of_its_own() {
    let ran = speak(
        ari(false),
        Duration::ZERO,
        vec![
            Says(says("Checking the timetable.")),
            Says(says("And the bus.")),
        ],
        vec![SaysAsTheyWrite(calls("", &[shell("s1")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["send_message", "shell", "send_message"]);
}

/// Once the turn has sent there, a live chat isn't shown what is written with a later word.
#[test]
fn words_beside_a_rest_are_handed_back_where_the_word_was_not_shown() {
    let beside = [word("w2", false), ("r1", "rest", json!({}))];
    let ran = speak(
        ari(true),
        Duration::ZERO,
        vec![
            Says(calls("", &[word("w1", false)])),
            Says(calls("The bus is at 5.", &beside)),
        ],
        vec![SaysAsTheyWrite(calls("", &[shell("s1")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["send_message", "shell", "send_message"]);
    assert_eq!(ran.shown, "");
    let handed_back = ran.history.iter().flat_map(|m| &m.content).any(|b| {
        matches!(b, ContentBlock::ToolResult { tool_use_id, content, .. }
            if tool_use_id == "r1" && content.contains("only that with send_message"))
    });
    assert!(handed_back, "{:?}", ran.history);
}

#[test]
fn the_effort_the_agent_chose_outlasts_the_word() {
    let choose = calls("", &[("e", "set_effort", json!({"effort": "max"}))]);
    let ran = speak(
        ari(false),
        Duration::ZERO,
        vec![Says(choose), Says(says("Checking the timetable."))],
        vec![Says(rest())],
    );
    assert_eq!(ran.answered, [WORD, WORD, (false, Some(Effort::Max))]);
}

#[test]
fn a_turn_no_one_person_waits_on_is_never_asked_for_a_word() {
    let group = Waiting {
        who: None,
        ..ari(false)
    };
    let ran = speak(group, Duration::ZERO, vec![], vec![Says(says("At 4."))]);
    assert_eq!(ran.answered, [STEP]);
}

#[test]
fn time_that_ran_out_cancels_only_what_had_not_begun() {
    let turn = CancelToken::new();
    let begun = turn.child_until(Instant::now() + LATER);
    assert!(begun.is_timed() && begun.keep() && begun.keep());
    assert!(!begun.is_timed() && !begun.ran_out() && !begun.is_cancelled());

    let late = turn.child_until(Instant::now());
    assert!(!late.keep() && late.ran_out() && late.is_cancelled());
    assert!(!turn.is_cancelled());

    turn.cancel();
    assert!(begun.is_cancelled() && !begun.ran_out());
}

fn cut_off() -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta("Your train ".into()),
        ModelEvent::Stop(StopReason::MaxTokens),
    ]
}

#[test]
fn a_word_cut_off_by_its_length_is_finished_not_sent_in_part() {
    for streams in [false, true] {
        let words = vec![Says(cut_off())];
        let steps = vec![Says(says("is at 4."))];
        let ran = speak(ari(streams), Duration::ZERO, words, steps);
        assert!(ran.calls.is_empty(), "{:?}", ran.calls);
        assert!(lines(&ran.history).is_empty(), "told the word was whole");
        assert_eq!(ran.history.last().unwrap().text(), "is at 4.");
    }
}

/// After a send, plain text goes nowhere, so a later word is sent too.
#[test]
fn where_text_shows_as_it_is_written_a_word_after_a_send_is_sent() {
    let ran = speak(
        ari(true),
        Duration::ZERO,
        vec![
            Says(says("Checking the timetable.")),
            Says(says("And the bus.")),
        ],
        vec![
            SaysAsTheyWrite(calls("", &[word("w", false)])),
            Says(rest()),
        ],
    );
    assert_eq!(names(&ran), ["send_message", "send_message"]);
}

/// Plain text goes to the thread that opened the turn, and the second message may be from the main
/// chat.
#[test]
fn where_text_shows_as_it_is_written_a_word_for_a_message_from_elsewhere_is_sent() {
    let waiting = Waiting {
        thread: Some("m-7".into()),
        ..ari(true)
    };
    let ran = speak(
        waiting,
        Duration::ZERO,
        vec![
            Says(says("Checking the timetable.")),
            Says(says("And the bus.")),
        ],
        vec![SaysAsTheyWrite(calls("", &[shell("s1")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["shell", "send_message"]);
    assert_eq!(ran.calls[1].1.get("in_reply_to"), None);
}

/// That word isn't shown as it is written, but one cut off is finished in plain text.
#[test]
fn a_cut_off_word_for_a_message_from_elsewhere_keeps_its_start() {
    let waiting = Waiting {
        thread: Some("m-7".into()),
        ..ari(true)
    };
    let ran = speak(
        waiting,
        Duration::ZERO,
        vec![Says(says("Checking.")), Says(cut_off())],
        vec![
            SaysAsTheyWrite(calls("", &[shell("s1")])),
            Says(says("is at 4.")),
        ],
    );
    assert_eq!(names(&ran), ["shell"]);
    assert_eq!(
        ran.shown,
        format!("Checking.{STEP_END}\n\nYour train is at 4.")
    );
}

/// A `shell` call that runs until the model has been `asked` for a word, or has `begun` one.
fn slow(until: &str) -> (&'static str, &'static str, Value) {
    ("s1", "shell", json!({"until": until}))
}

/// Long enough that a busy machine answers the request before it, which is let go otherwise.
const DURING: Duration = Duration::from_millis(300);

fn called(message: &Message) -> Vec<&str> {
    message
        .tool_uses()
        .iter()
        .map(|(_, name, _)| *name)
        .collect()
}

#[test]
fn a_slow_call_goes_on_while_they_get_a_word() {
    let ran = speak(
        ari(false),
        DURING,
        vec![Says(says("Searching the timetable."))],
        vec![Says(calls("", &[slow("begun")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["shell", "send_message"]);
    assert_eq!(ran.calls[1].1["text"], "Searching the timetable.");
    assert_eq!(ran.answered, [STEP, WORD, STEP]);
    // Later requests read the word where the model would have written it, before the call.
    assert_eq!(called(&ran.history[1]), ["send_message", "shell"]);
    let results = ran.history[2].content.iter();
    let results = results.filter(|b| matches!(b, ContentBlock::ToolResult { .. }));
    assert_eq!(results.count(), 2);
    assert!(lines(&ran.history)[0].contains("you last wrote to them"));
}

#[test]
fn where_text_shows_as_it_is_written_the_word_in_a_slow_call_is_plain_text() {
    let ran = speak(
        ari(true),
        DURING,
        vec![Says(says("Searching the timetable."))],
        vec![Says(calls("", &[slow("begun")])), Says(says("At 4."))],
    );
    assert_eq!(names(&ran), ["shell"]);
    assert_eq!(
        ran.shown,
        format!("Searching the timetable.{STEP_END}\n\nAt 4.")
    );
    assert_eq!(ran.history[1].text(), "Searching the timetable.");
    assert_eq!(called(&ran.history[1]), ["shell"]);
    // Saved with the word, so a restart while the call runs doesn't ask for another.
    assert!(ran.history[1].wait.unwrap().replied);
}

/// It was written before the word was, so it may say the same again, or be the answer.
#[test]
fn a_message_behind_a_slow_call_is_handed_back_once_they_have_had_a_word() {
    let pay = ("p1", "pay", json!({"amount": 5}));
    for (streams, between) in [
        (false, None),
        (true, None),
        (false, Some(&pay)),
        (true, Some(&pay)),
    ] {
        let mut step = vec![slow("begun")];
        step.extend(between.cloned());
        step.extend([word("w2", false), ("r1", "rest", json!({}))]);
        let ran = speak(
            ari(streams),
            DURING,
            vec![Says(says("Searching the timetable."))],
            vec![Says(calls("", &step)), Says(rest())],
        );
        let sent: Vec<_> = (ran.calls.iter())
            .filter(|(name, _)| name == "send_message")
            .map(|(_, input)| input["text"].clone())
            .collect();
        let first: &[&str] = if streams {
            &[]
        } else {
            &["Searching the timetable."]
        };
        assert_eq!(sent, first);
        assert_eq!(names(&ran).contains(&"pay"), between.is_some());
        // The turn goes on, so an answer that was handed back can still be sent.
        assert_eq!(ran.answered, [STEP, WORD, STEP]);
        let told = ran.history[2].content.iter().any(|b| {
            matches!(b, ContentBlock::ToolResult { tool_use_id, content, is_error: true, .. }
                if tool_use_id == "w2" && content.contains("not sent"))
        });
        assert!(told);
    }
}

#[test]
fn a_call_that_ends_before_the_word_has_begun_leaves_it_unsaid() {
    let ran = speak(
        ari(false),
        DURING,
        vec![Silence],
        vec![Says(calls("", &[slow("asked")])), Says(rest())],
    );
    assert_eq!(names(&ran), ["shell"]);
    assert_eq!(ran.answered, [STEP, STEP]);
}

/// The approval counts the calls of its message, which the word has joined.
#[test]
fn an_approval_after_a_slow_call_runs_what_was_approved_and_no_word_twice() {
    let pay = ("p1", "pay", json!({"amount": 5}));
    let ran = speak(
        ari(false),
        DURING,
        vec![Says(says("Buying your ticket."))],
        vec![Says(calls("", &[slow("begun"), pay])), Says(rest())],
    );
    assert_eq!(names(&ran), ["shell", "send_message", "pay"]);
    assert_eq!(called(&ran.history[1]), ["send_message", "shell", "pay"]);
}
