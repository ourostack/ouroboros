//! A turn that answers someone on a chat tells the model, under each batch of tool results, how
//! long they have waited and when it last wrote to them. Nothing is held or refused: every call
//! runs as the model asked.

use crate::patience::PATIENCE;
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_core::waiting::{NOT_SENT, OVERTAKEN, SIZE, Wait, Waiting, is_line, is_look, look_again};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Each scripted step moves the clock to its time (ms since the turn started) before replying. One
/// with nothing in it is refused, for another model to answer, and one that only stops is a
/// request to repair.
struct Steps {
    clock: Arc<ManualClock>,
    /// When they send each message that joins the turn, during the step after it.
    heard: Mutex<VecDeque<u64>>,
    steps: Mutex<VecDeque<(u64, Vec<ModelEvent>)>>,
    /// What each request ended in.
    asked: Mutex<Vec<String>>,
}

impl ModelExecutor for Steps {
    fn complete(&self, req: &ModelRequest, turn: &CancelToken) -> Result<ModelStream, ModelError> {
        let last = req.messages.last().unwrap().text();
        self.asked.lock().unwrap().push(last);
        let (at, events) = self.steps.lock().unwrap().pop_front().unwrap();
        let now = self.clock.now_ms();
        self.clock.advance(at.saturating_sub(now));
        let mut heard = self.heard.lock().unwrap();
        while let Some(sent) = heard.pop_front_if(|sent| *sent <= at) {
            turn.steer_said("and this", Vec::new(), sent);
        }
        if events.is_empty() {
            return Err(ModelError::RefusedForNow {
                category: "cyber".into(),
                fallback: Box::new(ouro_core::ModelFallback {
                    from: "test-model".into(),
                    to: "other-model".into(),
                    answered: false,
                    tried: vec![ouro_core::exec::TriedModel {
                        model: "test-model".into(),
                        outcome: "cyber".into(),
                        said: None,
                    }],
                    then: Vec::new(),
                }),
            });
        }
        if let [ModelEvent::Stop(_)] = events[..] {
            return Err(ModelError::InvalidRequest("a stored block".into()));
        }
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// `send_message` (fails when its input says `fail`), `shell`, `book` and `rest`; logs every call that ran.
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
            ToolDescriptor::new("book", "book", json!({}))
                .with_effect(Effect::Consequential, false),
            ToolDescriptor::new("look", "look up", json!({})).with_effect(Effect::Read, true),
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
        no_word_yet: None,
        sense: "teams".into(),
        conversation_id: "c1".into(),
        thread: None,
        streams,
        wrote: false,
        word_within: None,
        word_late: None,
        lets_go_after: None,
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
    let (history, ran, _) = run_opened(false, waiting, streaming, steps, heard);
    (history, ran)
}

/// [`run_hearing`] for a turn that opens with news or not, with what it streamed too.
fn run_opened(
    news: bool,
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
) -> (Vec<Message>, Vec<String>, String) {
    let (history, ran, shown, _) = run_asked(news, waiting, streaming, steps, heard);
    (history, ran, shown)
}

/// [`run_opened`], with what each request ended in.
fn run_asked(
    news: bool,
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
) -> (Vec<Message>, Vec<String>, String, Vec<String>) {
    let rests = |event: &ModelEvent| matches!(event, ModelEvent::Block(ContentBlock::ToolUse { name, .. }) if name == "rest");
    let rest_enabled = steps.iter().any(|(_, events)| events.iter().any(rests));
    let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
    cfg.waiting = waiting;
    cfg.rest_enabled = rest_enabled;
    run_with(&cfg, news, streaming, steps, heard)
}

fn run_with(
    cfg: &TurnConfig,
    news: bool,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
) -> (Vec<Message>, Vec<String>, String, Vec<String>) {
    let clock = Arc::new(ManualClock::new(0));
    let model = Steps {
        clock: Arc::clone(&clock),
        heard: Mutex::new(heard.iter().copied().collect()),
        steps: Mutex::new(steps.into()),
        asked: Mutex::default(),
    };
    let (history, ran, shown) = run_model(cfg, news, streaming, &clock, &model);
    (history, ran, shown, model.asked.into_inner().unwrap())
}

fn run_model(
    cfg: &TurnConfig,
    news: bool,
    streaming: bool,
    clock: &ManualClock,
    model: &dyn ModelExecutor,
) -> (Vec<Message>, Vec<String>, String) {
    let cancel = CancelToken::new();
    if news {
        cancel.opens_with_news();
    }
    let sink = MemorySink::default();
    run_recorded(cfg, cancel, streaming, clock, model, &sink)
}

fn run_recorded(
    cfg: &TurnConfig,
    cancel: CancelToken,
    streaming: bool,
    clock: &ManualClock,
    model: &dyn ModelExecutor,
    sink: &dyn TelemetrySink,
) -> (Vec<Message>, Vec<String>, String) {
    let tools = Tools::default();
    let (hooks, policy, approvals) = (
        Hooks::empty(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
    );
    let (redactor, rng) = (SecretRedactor::new(), SeqRng::default());
    let mut shown = String::new();
    let deps = TurnDeps {
        model,
        tools: &tools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: sink,
        redactor: &redactor,
        clock,
        rng: &rng,
        cancel: &cancel,
    };
    let mut history = Vec::new();
    let out = if streaming {
        run_turn_streaming(
            &deps,
            cfg,
            &mut history,
            Message::user_text("go"),
            &mut |words| shown.push_str(words),
        )
    } else {
        run_turn(&deps, cfg, &mut history, Message::user_text("go"))
    }
    .unwrap();
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    let ran = tools.ran.lock().unwrap().clone();
    (history, ran, shown)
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

/// The waiting line under each batch of tool results, in order, without the size of the answer,
/// which each has to say.
fn lines(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } if text.starts_with("[Ari ") => {
                assert!(text.contains(SIZE), "{text}");
                Some(text.replace(SIZE, ""))
            }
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
    /// Thinks, saying nothing, until it is let go.
    Silence,
    Says(Vec<ModelEvent>),
    /// The same, while they send another message.
    SaysAsTheyWrite(Vec<ModelEvent>),
    /// Thinks while they send another message. Let go for that, it ends; otherwise it goes on.
    ThinksAsTheyWrite(Box<Answer>),
    /// Says it, while they write one once the turn goes on with it.
    TakenAsTheyWrite(Vec<ModelEvent>),
    /// The same, once it has thought for twice as long as they wait for a word.
    SaysSlowly(Duration, Vec<ModelEvent>),
    Fails(ModelError),
    /// Begins to say it, and is blocked once they have sent another message.
    BlockedAsTheyWrite(Vec<ModelEvent>),
    /// Does, once the turn has long gone on with the word.
    AWhileLater(Box<Answer>),
    /// Begins to say it, then hangs while they write.
    HangsOnceBegun(Vec<ModelEvent>),
    /// A word that begins, and fails once another model takes over from the request beside it.
    BreaksOffOnceHandedOver(ModelEvent, ModelError),
    /// Hangs, and an answer goes out beside the turn meanwhile.
    HangsAsTheyAreAnswered,
    /// Thinks for this long first.
    After(Duration, Box<Answer>),
    /// Begins to say it and never gets to its end, until it is let go.
    Hangs(Vec<ModelEvent>),
    /// Its provider has heard the request, and it thinks on as the other answer says.
    Heard(Box<Answer>),
    /// Somebody stops the turn.
    IsStopped,
    /// Panics while the turn reads it, and leaves what it was asked under.
    Panics(Arc<Mutex<CancelToken>>),
    /// Thinks until that many words were asked for.
    OnceAsked(usize, Box<Answer>),
    /// Thinks until every word asked for is all there, and one at least.
    OnceWordBegan(Box<Answer>),
    /// With its request, the turn has read what was unread.
    Reads(Arc<AtomicBool>, Box<Answer>),
    /// Thinks until that many calls have begun to run.
    OnceCalled(usize, Box<Answer>),
    /// Thinks until that many of the turn's requests, but those for a word, were asked for.
    OnceStepsAsked(usize, Box<Answer>),
    /// A word that thinks until that many other requests have begun, unless it was asked for alone.
    OnceStepsBegan(usize, Box<Answer>),
}
use Answer::{
    AWhileLater, After, BlockedAsTheyWrite, BreaksOffOnceHandedOver, Fails, Hangs,
    HangsAsTheyAreAnswered, HangsOnceBegun, Heard, IsStopped, OnceAsked, OnceCalled,
    OnceStepsAsked, OnceStepsBegan, OnceWordBegan, Panics, Reads, Says, SaysAsTheyWrite,
    SaysSlowly, Silence, TakenAsTheyWrite, ThinksAsTheyWrite,
};

/// A model on real time, which answers the request for a first word apart from the turn's others.
struct Thinker {
    words: Mutex<VecDeque<Answer>>,
    steps: Mutex<VecDeque<Answer>>,
    /// Each answered request: whether it asked for a word, and its effort.
    answered: Mutex<Vec<(bool, Option<Effort>)>>,
    turn: CancelToken,
    words_asked: AtomicUsize,
    words_begun: Arc<AtomicUsize>,
    /// How many calls have begun to run.
    called: Arc<AtomicUsize>,
    /// How many requests of the turn's others have, which is once the turn's side knows.
    steps_begun: Arc<AtomicUsize>,
    /// Whether a word is asked for only after a request that had said nothing.
    word_follows: bool,
    /// Which model each request but those for a word asked, and what it was sent.
    stepped: Mutex<Vec<(String, Vec<ContentBlock>)>>,
    /// The end of each of those requests.
    read: Mutex<Vec<String>>,
    /// Each request for a word: whether a stand-in got it, and whether it was beside another.
    words_to: Mutex<Vec<(bool, bool)>>,
    /// Each repaired request: whether it was for a word, and whether a stand-in got it.
    repaired: Mutex<Vec<(bool, bool)>>,
}

const ASKED: &str = "you haven't written to them since they wrote";

impl Thinker {
    fn answer(
        &self,
        answer: Answer,
        asked: bool,
        req: &ModelRequest,
        token: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let think_until = |enough: &dyn Fn() -> bool| {
            let asked_at = Instant::now();
            while !enough() {
                if token.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                // Longer than any one answer's own patience, which says more.
                let waited = asked_at.elapsed();
                assert!(
                    waited < PATIENCE * 2,
                    "what this answer waits for never came"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        let begun = |enough: usize| self.words_begun.load(Ordering::SeqCst) >= enough;
        let written_once_taken = matches!(answer, TakenAsTheyWrite(_));
        let events = match answer {
            Says(events) | TakenAsTheyWrite(events) => events,
            SaysAsTheyWrite(events) => {
                token.begin();
                token.steer_said("and this", Vec::new(), BEGAN);
                events
            }
            ThinksAsTheyWrite(then) => {
                // What comes before the turn waits for this is read at once, and nothing hangs.
                think_until(&|| self.turn.alive_inside() == Alive::ModelOpen)?;
                token.steer_said("and this", Vec::new(), BEGAN);
                if token.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                return self.answer(*then, asked, req, token);
            }
            SaysSlowly(within, events) => {
                std::thread::sleep(within * 2);
                events
            }
            After(time, then) => {
                std::thread::sleep(time);
                return self.answer(*then, asked, req, token);
            }
            Fails(error) => return Err(error),
            BlockedAsTheyWrite(mut events) => {
                // Blocked before its end.
                events.retain(|event| !matches!(event, ModelEvent::Stop(_)));
                self.answered.lock().unwrap().push((asked, req.effort));
                let token = token.clone();
                let blocked = std::iter::once_with(move || {
                    token.steer_said("and this", Vec::new(), BEGAN);
                    Err(blocked_for_now())
                });
                return Ok(Box::new(events.into_iter().map(Ok).chain(blocked)));
            }
            AWhileLater(then) => {
                std::thread::sleep(SLOW);
                return self.answer(*then, asked, req, token);
            }
            HangsOnceBegun(mut events) => {
                events.retain(|event| !matches!(event, ModelEvent::Stop(_)));
                let token = token.clone();
                let hangs = std::iter::once_with(move || {
                    token.steer_said("and this", Vec::new(), BEGAN);
                    crate::patience::until("the hung request let go", || token.is_cancelled());
                    Err(ModelError::Cancelled)
                });
                return Ok(Box::new(events.into_iter().map(Ok).chain(hangs)));
            }
            BreaksOffOnceHandedOver(begins, error) => {
                let (token, begun) = (token.clone(), Arc::clone(&self.words_begun));
                let asked = self.words_asked.load(Ordering::SeqCst);
                let breaks_off = std::iter::once_with(move || {
                    begun.store(asked, Ordering::SeqCst);
                    crate::patience::until("the turn handed over", || !token.leaves_room());
                    Err(error)
                });
                return Ok(Box::new(std::iter::once(Ok(begins)).chain(breaks_off)));
            }
            HangsAsTheyAreAnswered => {
                token.steer_note("sent beside you: At 4.", None, false);
                token.asks_again();
                assert!(token.is_cancelled(), "it waited for a stuck request");
                return Err(ModelError::Cancelled);
            }
            IsStopped => {
                self.turn.cancel();
                return Err(ModelError::Cancelled);
            }
            Panics(under) => {
                *under.lock().unwrap() = token.clone();
                return Ok(Box::new(std::iter::from_fn(|| panic!("while it is read"))));
            }
            Silence => {
                let asked_at = Instant::now();
                let over = think_until(&|| asked_at.elapsed() >= PATIENCE);
                if asked {
                    self.words_begun.fetch_add(1, Ordering::SeqCst);
                }
                over?;
                panic!("nothing cut this silence short: the word may have been asked for before it")
            }
            Hangs(events) => {
                token.heard();
                self.answered.lock().unwrap().push((asked, req.effort));
                let token = token.clone();
                let hangs = std::iter::from_fn(move || {
                    while !token.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    None
                });
                return Ok(Box::new(events.into_iter().map(Ok).chain(hangs)));
            }
            Heard(then) => {
                token.heard();
                return self.answer(*then, asked, req, token);
            }
            OnceCalled(calls, then) => {
                think_until(&|| self.called.load(Ordering::SeqCst) >= calls)?;
                return self.answer(*then, asked, req, token);
            }
            OnceStepsAsked(steps, then) => {
                think_until(&|| self.stepped.lock().unwrap().len() >= steps)?;
                return self.answer(*then, asked, req, token);
            }
            OnceAsked(words, then) => {
                think_until(&|| self.words_asked.load(Ordering::SeqCst) >= words)?;
                return self.answer(*then, asked, req, token);
            }
            OnceStepsBegan(enough, then) => {
                let begun = || self.steps_begun.load(Ordering::SeqCst) >= enough;
                think_until(&|| begun() || !req.beside_another)?;
                return self.answer(*then, asked, req, token);
            }
            Reads(unread, then) => {
                unread.store(false, Ordering::SeqCst);
                return self.answer(*then, asked, req, token);
            }
            OnceWordBegan(then) => {
                think_until(&|| begun(self.words_asked.load(Ordering::SeqCst).max(1)))?;
                return self.answer(*then, asked, req, token);
            }
        };
        token.heard();
        self.answered.lock().unwrap().push((asked, req.effort));
        let last = req.messages.last().unwrap().text();
        self.read.lock().unwrap().push(last);
        let begun = match asked {
            true => &self.words_begun,
            false => &self.steps_begun,
        };
        let (token, begun) = (token.clone(), Arc::clone(begun));
        // Asked for what comes after its end, the turn has all of it.
        let over = asked.then(|| Arc::clone(&begun));
        let over = std::iter::from_fn(move || {
            over.iter().for_each(|over| {
                over.fetch_add(1, Ordering::SeqCst);
            });
            None
        });
        Ok(Box::new(
            events
                .into_iter()
                .enumerate()
                .map(move |(i, event)| {
                    // The turn has its first event by now, so nothing may cut the rest off. A word
                    // that nobody has seen yet still gives way to the answer.
                    let cut_off = !asked && i > 0 && token.is_cancelled();
                    assert!(!cut_off, "cut off once it had begun");
                    if written_once_taken && i == 1 {
                        while token.was_let_go().is_none() {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        token.steer_said("and this", Vec::new(), BEGAN);
                    }
                    if i == 1 && !asked {
                        begun.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(event)
                })
                .chain(over),
        ))
    }
}

/// The room every chat here has left: 2,000 bytes, at 2 for each token.
const ROOM_TOKENS: usize = 1_000;

impl ModelExecutor for Thinker {
    fn room_tokens(&self) -> Option<usize> {
        Some(ROOM_TOKENS)
    }

    fn complete(&self, req: &ModelRequest, token: &CancelToken) -> Result<ModelStream, ModelError> {
        assert!(Turn::current().is_some(), "asked outside its turn");
        let asked = req.messages.last().unwrap().text().contains(ASKED);
        let sent = req.messages.iter().flat_map(|m| m.content.clone());
        let mut sent: Vec<_> = sent.collect();
        if asked && self.word_follows {
            // The thread of the request before it may start late, and would then take the answer
            // meant for the step after.
            sent.pop();
            let first = (req.asked_model().to_string(), sent.clone());
            let came = |before: &[(String, _)]| match req.beside_another {
                true => before.contains(&first),
                false => !before.is_empty(),
            };
            let asked_at = Instant::now();
            while !came(&self.stepped.lock().unwrap()) {
                let waited = asked_at.elapsed();
                assert!(waited < PATIENCE, "a word was asked for before the answer");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if let Some(BackupTeller(teller)) = &req.on_backup {
            // As if a backup answered it at once, whatever the turn does with that.
            teller.standing_in(&StandIn {
                backup: "second/small",
                out: &[],
                beside_answer: false,
            });
            teller.answered("first/big", AnsweredBy::BackupText, "second/small");
        }
        let answers = if asked { &self.words } else { &self.steps };
        let answer = answers.lock().unwrap().pop_front();
        if req.thinking.is_none() {
            let mut repaired = self.repaired.lock().unwrap();
            repaired.push((asked, req.is_handed_over()));
        }
        if asked {
            let to = (req.is_handed_over(), req.beside_another);
            self.words_to.lock().unwrap().push(to);
            self.words_asked.fetch_add(1, Ordering::SeqCst);
        } else {
            // Less what only this one was told, of a word that was on its way.
            sent.retain(|block| !format!("{block:?}").contains("being written"));
            let first = (req.asked_model().to_string(), sent);
            self.stepped.lock().unwrap().push(first);
        }
        self.answer(answer.expect("no answer left"), asked, req, token)
    }
}

/// `send_message`, `shell`, `set_effort` and `rest`; keeps each call but the last's.
struct Kept {
    calls: Mutex<Vec<(String, Value)>>,
    turn: CancelToken,
    clock: Arc<ManualClock>,
    called: Arc<AtomicUsize>,
    sink: MemorySink,
    /// What they were shown or sent, each with how many rows of the first request there were then.
    got: Mutex<Vec<(String, usize)>>,
}

impl Kept {
    fn they_get(&self, text: &str) {
        let rows = self.sink.names();
        let rows = rows.iter().filter(|n| n.starts_with("first_request_"));
        let got = (text.to_string(), rows.count());
        self.got.lock().unwrap().push(got);
    }
}

impl ToolExecutor for Kept {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name: &str| {
            ToolDescriptor::new(name, "does it", json!({})).with_effect(Effect::Write, false)
        };
        let mut tools: Vec<_> = ["send_message", "set_effort", "shell", "rest"]
            .map(tool)
            .into();
        let looks = |name: &str| ToolDescriptor::new(name, "looks", json!({})).for_nothing();
        tools.push(looks("look_up"));
        tools.push(looks("web_look").for_web_lookup());
        tools
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        token: &CancelToken,
    ) -> ToolOutcome {
        if call.input["for"] == "ever" {
            self.called.fetch_add(1, Ordering::SeqCst);
            while !token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            return ToolOutcome::error("stopped");
        }
        self.execute(call, ctx)
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name == "rest" {
            return ToolOutcome::ok("rested");
        }
        if let Some(size) = call.input["size"].as_u64() {
            let fits = ctx.room_bytes.is_some_and(|room| room as u64 >= size);
            return ToolOutcome::ok(match fits {
                true => "x".repeat(size as usize),
                false => "doesn't fit".into(),
            });
        }
        self.called.fetch_add(1, Ordering::SeqCst);
        if call.input["command"] == "stop" {
            self.turn.cancel();
        }
        if call.input["command"] == "slow" {
            std::thread::sleep(SLOW);
        }
        if call.name == "send_message" {
            self.they_get(call.input["text"].as_str().unwrap());
        }
        if call.input["cmd"] == "slow" {
            self.turn.steer_said("and this", Vec::new(), BEGAN);
            self.clock.advance(2 * LATER.as_millis() as u64);
        }
        if call.input["cmd"] == "a second" {
            self.clock.advance(1_000);
        }
        if call.input["cmd"] == "slow, then they write" {
            self.clock.advance(1_000);
            let now = self.clock.now_ms();
            self.turn.steer_said("and this", Vec::new(), now);
        }
        let kept = (call.name.clone(), call.input.clone());
        self.calls.lock().unwrap().push(kept);
        if call.name == "set_effort" {
            return ToolOutcome::ok(ouro_core::effort::effort_set(
                Effort::Max,
                call.input["for"] == "turn",
            ));
        }
        ToolOutcome::ok("ok")
    }
}

struct Ran {
    history: Vec<Message>,
    calls: Vec<(String, Value)>,
    answered: Vec<(bool, Option<Effort>)>,
    read: Vec<String>,
    words_to: Vec<(bool, bool)>,
    repaired: Vec<(bool, bool)>,
    /// What was shown as it was written.
    shown: String,
    /// What its records say of the word, each with the turn's id.
    told: Vec<String>,
    /// What they say of the request that went on beside it, and when that was.
    beside: Vec<(String, u64)>,
    got: Vec<(String, usize)>,
    /// What each of its answers came to.
    ended: Vec<Reached>,
    /// What was said of the backup model and its answers, in order.
    credited: Vec<&'static str>,
    /// What its records say of each request for a word.
    requested: Vec<TelemetryEvent>,
    /// How many requests in a row had hung by then, each time one was let go for that.
    hung: Vec<u64>,
    stepped: Vec<(String, Vec<ContentBlock>)>,
    /// The hooks that ran for its look-ups, in order.
    hooked: Vec<Value>,
}

/// Runs a turn whose first word is due after `within`.
fn speak(waiting: Waiting, within: Duration, words: Vec<Answer>, steps: Vec<Answer>) -> Ran {
    speak_on(CancelToken::new(), waiting, within, words, steps)
}

/// A turn that another session's news opened, before anybody wrote.
fn on_news() -> CancelToken {
    let turn = CancelToken::new();
    turn.opens_with_news();
    turn.opens_unasked();
    turn
}

/// A turn that another session's news opened, for somebody who wrote and waits.
fn news_for_who_waits() -> CancelToken {
    let turn = CancelToken::new();
    turn.opens_with_news();
    turn
}

fn speak_on(
    cancel: CancelToken,
    waiting: Waiting,
    within: Duration,
    words: Vec<Answer>,
    steps: Vec<Answer>,
) -> Ran {
    speak_with(|_| (), cancel, waiting, within, words, steps)
}

fn speak_with(
    set: impl FnOnce(&mut TurnConfig),
    cancel: CancelToken,
    waiting: Waiting,
    within: Duration,
    words: Vec<Answer>,
    steps: Vec<Answer>,
) -> Ran {
    speak_about_with(
        set,
        cancel,
        waiting,
        within,
        words,
        steps,
        Message::user_text("When is my train?"),
    )
}

fn speak_about(
    cancel: CancelToken,
    waiting: Waiting,
    within: Duration,
    words: Vec<Answer>,
    steps: Vec<Answer>,
    go: Message,
) -> Ran {
    speak_about_with(|_| (), cancel, waiting, within, words, steps, go)
}

fn speak_about_with(
    set: impl FnOnce(&mut TurnConfig),
    cancel: CancelToken,
    waiting: Waiting,
    within: Duration,
    words: Vec<Answer>,
    steps: Vec<Answer>,
    go: Message,
) -> Ran {
    let streams = waiting.streams;
    let handed_over = waiting.sense == "imessage";
    let called = Arc::<AtomicUsize>::default();
    let model = Thinker {
        words: Mutex::new(words.into()),
        steps: Mutex::new(steps.into()),
        answered: Mutex::default(),
        turn: cancel.clone(),
        words_asked: AtomicUsize::default(),
        words_begun: Arc::default(),
        called: Arc::clone(&called),
        steps_begun: Arc::default(),
        word_follows: !within.is_zero(),
        stepped: Mutex::default(),
        read: Mutex::default(),
        words_to: Mutex::default(),
        repaired: Mutex::default(),
    };
    let clock = Arc::new(ManualClock::new(BEGAN));
    let tools = Kept {
        calls: Mutex::default(),
        turn: cancel.clone(),
        clock: Arc::clone(&clock),
        called,
        sink: MemorySink::default(),
        got: Mutex::default(),
    };
    let (hooks, policy, approvals) = (
        Hooks::from_json(
            r#"{"hooks":[
              {"event":"PreToolUse","matcher":"look_up","action":{"decision":"allow"}},
              {"event":"PostToolUse","matcher":"look_up","action":{"decision":"allow"}}
            ]}"#,
            Arc::new(SecretRedactor::new()),
        )
        .unwrap(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
    );
    let (redactor, rng) = (SecretRedactor::new(), SeqRng::default());
    let deps = TurnDeps {
        model: &model,
        tools: &tools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &tools.sink,
        redactor: &redactor,
        clock: clock.as_ref(),
        rng: &rng,
        cancel: &cancel,
    };
    let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
    let ended = Arc::new(Ended::default());
    cfg.on_backup = Some(BackupTeller(ended.clone()));
    cfg.effort = Some(Effort::High);
    // Gone from a request that was repaired.
    cfg.thinking = Some(ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    cfg.rest_enabled = true;
    set(&mut cfg);
    cfg.waiting = Some(Waiting {
        word_within: Some(within),
        wait: Wait::since(BEGAN),
        ..waiting
    });
    let (mut history, mut shown) = (Vec::new(), String::new());
    // A host hands every chat's text over as it is written, also where nobody sees it so.
    let out = if streams || handed_over {
        run_turn_streaming(&deps, &cfg, &mut history, go, &mut |text| {
            if streams {
                tools.they_get(text);
                shown += text;
            }
        })
    } else {
        run_turn(&deps, &cfg, &mut history, go)
    };
    // A block with no model to stand in ends the turn.
    let blocked = matches!(&out, Err(TurnError::Model(ModelError::Refused(_))));
    assert!(out.is_ok() || blocked, "{out:?}");
    assert!(
        model.words.lock().unwrap().is_empty(),
        "a word wasn't asked for"
    );
    assert!(
        model.steps.lock().unwrap().is_empty(),
        "the turn ended early"
    );
    let events = tools.sink.events();
    let of = |kind: &str| -> Vec<_> {
        let found = (events.iter()).filter_map(|e| Some((e, e.name.strip_prefix(kind)?)));
        let of_this_turn = found.map(|(e, rest)| {
            assert_eq!(e.attrs["turn_id"], events[0].attrs["turn_id"]);
            (rest.to_string(), e.ts_ms)
        });
        of_this_turn.collect()
    };
    let requested = events.iter().filter(|e| e.name == "word_request");
    let hung = (events.iter()).filter(|e| e.name == "hung_request_let_go");
    let hooked = events.iter().filter(|e| e.name == "hook_run");
    Ran {
        hooked: hooked.map(|e| e.attrs["hook_event"].clone()).collect(),
        requested: requested.cloned().collect(),
        hung: hung.filter_map(|e| e.attrs["times"].as_u64()).collect(),
        told: of("first_word_")
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
        beside: of("first_request_"),
        history,
        calls: tools.calls.into_inner().unwrap(),
        got: tools.got.into_inner().unwrap(),
        answered: model.answered.into_inner().unwrap(),
        read: model.read.into_inner().unwrap(),
        words_to: model.words_to.into_inner().unwrap(),
        repaired: model.repaired.into_inner().unwrap(),
        shown,
        ended: ended.0.lock().unwrap().clone(),
        credited: ended.1.lock().unwrap().clone(),
        stepped: model.stepped.into_inner().unwrap(),
    }
}

fn rest() -> Vec<ModelEvent> {
    calls("", &[("r", "rest", json!({"reason": "answered"}))])
}

fn names(ran: &Ran) -> Vec<&str> {
    ran.calls.iter().map(|(name, _)| name.as_str()).collect()
}

/// Late enough that no busy machine's turn goes back past 0.
const BEGAN: u64 = 3_600_000;
const SLOW: Duration = Duration::from_millis(50);
/// Long enough for a request to fail, or answer, before a word is due.
const UNHURRIED: Duration = Duration::from_millis(500);
const SOON: Duration = Duration::from_millis(20);
/// Long enough for what is on its way to come first, on a busy machine too.
const A_WHILE: Duration = Duration::from_secs(1);
const LATER: Duration = Duration::from_secs(600);
const WORD: (bool, Option<Effort>) = (true, Some(Effort::High));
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
    // At another effort, its request would lose the chat's prompt cache.
    assert_eq!(ran.answered, [WORD, STEP, STEP]);
    assert!(!ran.history.iter().any(|m| m.text().contains(ASKED)));
}

/// Whether the word is slow because its request lost the prompt cache can be looked up afterwards.
#[test]
fn what_each_words_request_read_from_the_cache_is_on_record() {
    let used = Usage {
        input_tokens: 7,
        output_tokens: 5,
        cache_read_tokens: 400_000,
        cache_write_tokens: 40,
        ..Default::default()
    };
    let word = || {
        let mut events = says("Checking the timetable.");
        events.insert(0, ModelEvent::Usage(used));
        Says(events)
    };
    let beside = speak(ari(false), SOON, vec![word()], vec![Silence, Says(rest())]);
    let alone = speak(ari(false), Duration::ZERO, vec![word()], vec![Says(rest())]);
    for ran in [beside, alone] {
        let [request] = &ran.requested[..] else {
            panic!("{:?}", ran.requested);
        };
        let number = |key: &str| request.attrs[key].as_u64();
        assert_eq!(number("input_tokens"), Some(7));
        assert_eq!(number("cache_read_tokens"), Some(400_000));
        assert_eq!(number("cache_write_tokens"), Some(40));
        assert!(number("first_byte_ms").is_some());
        assert!(request.attrs.contains_key("turn_id"));
    }
}

#[test]
fn a_repaired_request_that_stays_silent_still_leaves_room_for_a_first_word() {
    let ran = speak(
        ari(false),
        SOON,
        vec![Says(words_with_more(false).remove(0))],
        vec![
            Fails(ModelError::InvalidRequest("invalid thinking".into())),
            OnceWordBegan(Box::new(Says(says("At 4.")))),
        ],
    );
    assert_eq!(ran.answered, [WORD, STEP]);
    assert_eq!(names(&ran), ["send_message", "send_message"]);
    assert_eq!(ran.calls[1].1["text"], "At 4.");
}

#[test]
fn a_delayed_picture_refusal_does_not_remember_a_failed_omission() {
    let go = Message::user(vec![
        ContentBlock::text("Read the good picture after the damaged one."),
        ContentBlock::media("good", "image/png", None),
        ContentBlock::media("damaged", "image/jpeg", None),
    ]);
    let ran = speak_about(
        CancelToken::new(),
        ari(false),
        SOON,
        vec![Says(words_with_more(false).remove(0))],
        vec![
            Fails(ModelError::InvalidRequest("bad picture".into())),
            Fails(ModelError::InvalidRequest("not the thinking".into())),
            OnceWordBegan(Box::new(Fails(ModelError::InvalidRequest(
                "still a bad picture".into(),
            )))),
            Says(calls("", &[shell("look")])),
            Says(rest()),
        ],
        go,
    );
    assert_eq!(pictures(&ran.stepped[2]), ["damaged"]);
    assert_eq!(pictures(&ran.stepped[3]), ["good"]);
    assert_eq!(pictures(ran.stepped.last().unwrap()), ["good"]);
}

/// The line was asked for with both pictures, and is refused once the turn knows which one is
/// damaged. Only that one stays out.
#[test]
fn a_line_refused_after_a_step_blames_no_good_picture() {
    let invalid = || Fails(ModelError::InvalidRequest("bad picture".into()));
    let line = Says(words_with_more(false).remove(0));
    let ran = speak_about_with(
        |cfg| cfg.thinking = None,
        CancelToken::new(),
        ari(false),
        UNHURRIED,
        vec![OnceStepsAsked(3, Box::new(invalid())), line],
        vec![
            invalid(),
            OnceAsked(1, Box::new(look_up("l1"))),
            OnceAsked(2, Box::new(look_up("l2"))),
            Says(rest()),
        ],
        Message::user(vec![
            ContentBlock::text("Which of these is my train?"),
            ContentBlock::media("damaged", "image/png", None),
            ContentBlock::media("good", "image/png", None),
        ]),
    );
    assert_eq!(reached(&ran)[0], "Checking the timetable.");
    for step in &ran.stepped[1..] {
        assert_eq!(pictures(step), ["good"]);
    }
}

/// The pictures that a request other than a word's was sent.
fn pictures((_, sent): &(String, Vec<ContentBlock>)) -> Vec<String> {
    let sent = Message::user(sent.clone());
    sent.media_handles().map(str::to_owned).collect()
}

/// Each word asked for has one ending on record, with the turn's own id.
#[test]
fn the_record_says_whose_words_reached_them() {
    let word = || Says(says("Checking the timetable."));
    let blank = || Says(vec![ModelEvent::Stop(StopReason::EndTurn)]);
    let text = || Says(says("At 4."));
    let whole = || Says(calls("At 4.", &[("r", "rest", json!({}))]));
    let late = |answer| OnceAsked(2, Box::new(answer));
    for streams in [false, true] {
        let told = |words, steps| speak(ari(streams), SOON, words, steps).told;
        assert_eq!(
            told(vec![word()], vec![Silence, Says(rest())]),
            ["due", "from_word_step"]
        );
        assert_eq!(
            told(vec![whole()], vec![Silence]),
            ["due", "from_word_step"]
        );
        assert_eq!(
            told(vec![blank(), blank()], vec![late(text()),]),
            ["due", "from_turn"]
        );
        assert_eq!(
            told(vec![blank(), blank()], vec![late(Says(rest()))]),
            ["due", "none"]
        );
    }
    let send = || Says(calls("", &[self::word("w", false)]));
    let ran = speak(
        ari(false),
        SOON,
        vec![blank(), blank()],
        vec![late(send()), Says(rest())],
    );
    assert_eq!(ran.told, ["due", "from_turn"]);
    // The turn is stopped after the send.
    let stops = ("s", "shell", json!({"command": "stop"}));
    let both = Says(calls("", &[self::word("w", false), stops]));
    let ran = speak(ari(false), SOON, vec![blank(), blank()], vec![late(both)]);
    assert_eq!(ran.told, ["due", "from_turn"]);
    // Plain text was on their screen as it was written, though the turn had to go on.
    let mut wrote_call = says("Let me check.");
    wrote_call.pop();
    wrote_call.push(ModelEvent::Stop(StopReason::WroteCall));
    let ran = speak(
        ari(true),
        SOON,
        vec![blank(), blank()],
        vec![late(Says(wrote_call)), Says(rest())],
    );
    assert_eq!(ran.told, ["due", "from_turn"]);
    let quick = speak(ari(false), LATER, vec![], vec![text()]);
    assert!(quick.told.is_empty());
}

/// Whether it was worth keeping can't be told from whose words went out.
#[test]
fn the_record_says_what_became_of_the_request_beside_the_word() {
    let blocked = || Fails(blocked_for_now());
    let once_begun = |answer| OnceWordBegan(Box::new(answer));
    for streams in [false, true] {
        let more = || Says(words_with_more(streams).remove(0));
        let whole = || Says(says("At 4."));
        let kinds = |ran: Ran| -> Vec<String> {
            // When it was asked, which was before the turn came to put it down.
            assert!(ran.beside[0].1 < BEGAN, "{:?}", ran.beside);
            ran.beside.into_iter().map(|(kind, _)| kind).collect()
        };
        let told = |words, mut steps: Vec<Answer>| {
            // Where text isn't shown live, it is handed back to be sent.
            if !streams && steps.len() > 1 {
                steps.push(Says(rest()));
            }
            kinds(speak(ari(streams), SOON, words, steps))
        };
        let answered = told(vec![more()], vec![once_begun(whole())]);
        assert_eq!(answered, ["asked", "answered"]);
        let stopped = told(vec![more()], vec![once_begun(blocked()), whole()]);
        assert_eq!(stopped, ["asked", "stopped"]);
        let invalid = Fails(ModelError::InvalidRequest("no".into()));
        let failed = kinds(speak(
            ari(streams),
            SOON,
            vec![more()],
            vec![once_begun(invalid), whole()],
        ));
        assert_eq!(failed, ["asked", "failed"]);
        let silent = once_begun(Says(vec![ModelEvent::Stop(StopReason::EndTurn)]));
        let silent = told(vec![more()], vec![silent, whole()]);
        assert_eq!(silent, ["asked", "said_nothing"]);
        for quiet in [rest(), says("NO_REPLY")] {
            let rested = told(vec![more()], vec![once_begun(Says(quiet)), whole()]);
            assert_eq!(rested, ["asked", "rested"]);
        }
        let begun_then = |stop| {
            let events = vec![ModelEvent::TextDelta("At ".into()), ModelEvent::Stop(stop)];
            once_begun(Says(events))
        };
        let refusal = StopReason::Other("refusal".into());
        let ran = speak_on(
            CancelToken::new(),
            ari(streams),
            SOON,
            vec![more()],
            vec![begun_then(refusal)],
        );
        assert_eq!(kinds(ran), ["asked", "stopped"]);
        // The stand-in's own request, after one that was blocked before a word was due.
        let steps = vec![blocked(), once_begun(whole())];
        let stand_in = speak(ari(streams), UNHURRIED, vec![more()], steps);
        assert_eq!(kinds(stand_in), ["asked", "answered"]);
        let all = Says(calls("At 4.", &[("r", "rest", json!({}))]));
        let nothing_promised = told(vec![all], vec![Silence]);
        assert_eq!(nothing_promised, ["asked", "let_go_nothing_promised"]);
        let work = OnceAsked(2, Box::new(Says(calls("", &[shell("s1")]))));
        let handed_over = told(vec![blocked(), more()], vec![Silence, work, whole()]);
        let over = "let_go_turn_handed_over";
        assert_eq!(handed_over, ["asked", over, "asked", "answered"]);
        let ended = told(vec![IsStopped], vec![Silence]);
        assert_eq!(ended, ["asked", "let_go_turn_went_on"]);
        let wrote = SaysAsTheyWrite(words_with_more(streams).remove(0));
        let steps = vec![Silence, Silence, Says(rest())];
        let within = Duration::from_millis(150);
        let ran = speak(ari(streams), within, vec![wrote, whole()], steps);
        let (wrote, then) = ("let_go_more_to_read", "let_go_nothing_promised");
        assert_eq!(kinds(ran), ["asked", wrote, "asked", then]);
        let (words, mut steps) = (vec![more()], vec![Silence, whole()]);
        steps.extend((!streams).then(|| Says(rest())));
        let ran = speak_on(news_for_who_waits(), ari(streams), SOON, words, steps);
        assert_eq!(kinds(ran), ["asked", "let_go_read_news"]);
    }
    let quick = speak(ari(false), LATER, vec![], vec![Says(says("At 4."))]);
    assert!(quick.beside.is_empty());
}

/// The rows are written late, and each says when the thing itself happened.
#[test]
fn the_record_of_the_request_beside_a_word_keeps_its_own_times() {
    let slow = || calls("", &[("s", "shell", json!({"command": "slow"}))]);
    let more = || words_with_more(false).remove(0);
    let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap();
    let times = |ran: Ran, how: &str| match &ran.beside[..] {
        [(_, asked), (became, at)] if became == how => (*asked, *at),
        other => panic!("{other:?}"),
    };
    // It thought for a while, and began to answer before its slow call ran.
    let answer = OnceWordBegan(Box::new(SaysSlowly(SOON, slow())));
    let steps = vec![answer, Says(rest())];
    let ran = speak(ari(false), SOON, vec![Says(more())], steps);
    let (asked, answered) = times(ran, "answered");
    // Each is rounded to a millisecond.
    assert!(asked + ms(SOON * 2) <= answered + 1, "{asked}, {answered}");
    // They wrote, so it was let go before the next answer's slow call ran.
    let words = vec![SaysAsTheyWrite(more())];
    let steps = vec![Silence, Says(slow()), Says(rest())];
    let ran = speak(ari(false), UNHURRIED, words, steps);
    let (_, let_go) = times(ran, "let_go_more_to_read");
    for at in [answered, let_go] {
        assert!(at + ms(SLOW) <= BEGAN + 1, "when it was written: {at}");
    }
}

/// Each row is a write to the disk.
#[test]
fn the_answer_goes_out_before_what_became_of_it_is_put_down() {
    for streams in [false, true] {
        let word = Says(words_with_more(streams).remove(0));
        let answer = OnceWordBegan(Box::new(Says(says("At 4."))));
        let ran = speak(ari(streams), SOON, vec![word], vec![answer]);
        let answer = ran.got.iter().find(|(text, _)| text.contains("At 4."));
        assert_eq!(answer.unwrap().1, 0, "{:?}", ran.got);
        assert_eq!(ran.beside.len(), 2);
    }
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
    for lasts in ["step", "turn"] {
        let choose = calls(
            "",
            &[("e", "set_effort", json!({"effort": "max", "for": lasts}))],
        );
        let ran = speak(
            ari(false),
            Duration::ZERO,
            vec![Says(choose), Says(says("Checking the timetable."))],
            vec![Says(rest())],
        );
        let max = Some(Effort::Max);
        assert_eq!(ran.answered, [WORD, (true, max), (false, max)], "{lasts}");
    }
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
fn news_is_owed_no_word_until_they_write() {
    for streams in [false, true] {
        let quiet = vec![Says(calls("", &[shell("s1")])), Says(rest())];
        let ran = speak_on(on_news(), ari(streams), Duration::ZERO, vec![], quiet);
        assert_eq!(ran.answered, [STEP, STEP]);

        let words = vec![Says(says("Checking the timetable."))];
        let written = vec![
            SaysAsTheyWrite(calls("", &[shell("s1")])),
            Says(says("AGAIN")),
            Says(rest()),
        ];
        let ran = speak_on(on_news(), ari(streams), Duration::ZERO, words, written);
        assert_eq!(ran.answered, [STEP, STEP, WORD, STEP]);

        // What gets a turn of its own isn't this turn's to answer.
        let overheard = on_news();
        overheard.steer_overheard("is this the right photo?");
        let quiet = vec![Says(calls("", &[shell("s1")])), Says(rest())];
        let ran = speak_on(overheard, ari(streams), Duration::ZERO, vec![], quiet);
        assert_eq!(ran.answered, [STEP, STEP]);
    }
}

/// Thinks about a note while they write, and has nothing to say about it.
fn thinks_about_a_note() -> Answer {
    ThinksAsTheyWrite(Box::new(Says(rest())))
}

#[test]
fn who_writes_while_it_thinks_about_a_note_is_read_at_once() {
    for streams in [false, true] {
        let earlier = [
            (vec![], 1),
            // A stand-in thinks about it.
            (vec![Fails(blocked_for_now())], 1),
            (vec![Says(calls("", &[shell("s1")]))], 1),
            (vec![thinks_about_a_note()], 2),
        ];
        for (mut steps, messages) in earlier {
            steps.extend([thinks_about_a_note(), Says(says("At 4."))]);
            let ran = speak_on(on_news(), ari(streams), LATER, vec![], steps);
            assert!(ran.history.last().unwrap().text().starts_with("At 4."));
            assert_eq!(ran.answered.len(), 1 + names(&ran).len());
            let said = format!("{:?}", ran.history);
            assert_eq!(said.matches("and this").count(), messages);
        }
    }
}

#[test]
fn what_it_did_about_a_note_before_they_wrote_isnt_done_again() {
    let sends = calls("", &[word("w1", false)]);
    let answers = Says(tells(false));
    let steps = vec![Says(sends), thinks_about_a_note(), answers, Says(rest())];
    let ran = speak_on(on_news(), ari(false), LATER, vec![], steps);
    assert_eq!(reached(&ran), ["on it", "The code is 4711."]);
    let said = format!("{:?}", ran.history);
    assert!(said.find("on it") < said.find("and this"));
}

/// They had waited longer than a word may take before it read them.
#[test]
fn who_wrote_during_a_slow_tool_gets_a_word_beside_the_next_request() {
    for streams in [false, true] {
        let slow = calls("", &[("s1", "shell", json!({"cmd": "slow"}))]);
        let answer = OnceWordBegan(Box::new(Says(says("At 4."))));
        let words = vec![Says(words_with_more(streams).remove(0))];
        let steps = vec![Says(slow), answer];
        let ran = speak_on(on_news(), ari(streams), LATER, words, steps);
        assert_eq!(reached(&ran), ["Checking the timetable.", "At 4."]);
        assert_eq!(ran.answered, [STEP, WORD, STEP]);
    }
}

/// The word is late, and they write once more while it is written beside the next request.
#[test]
fn who_writes_over_a_late_word_about_a_note_is_read_before_anything_goes_out() {
    for (streams, end) in chats() {
        let slow = calls("", &[("s1", "shell", json!({"cmd": "slow"}))]);
        let words = vec![
            SaysAsTheyWrite(says("Fetching the code.")),
            Says(says("Checking the timetable.")),
        ];
        let mut steps = vec![Says(slow), Silence, Says(tells(streams))];
        steps.extend(end);
        let ran = speak_on(on_news(), ari(streams), LATER, words, steps);
        let out = ["Checking the timetable.", "The code is 4711."];
        assert_eq!(reached(&ran), out);
        assert_eq!(ran.answered[..4], [STEP, WORD, WORD, STEP]);
        let said = format!("{:?}", ran.history);
        assert_eq!(said.matches("and this").count(), 2);
    }
}

/// The request had begun, so it couldn't give way to them. What the stand-in says first would be
/// asked about again if it hadn't read them.
#[test]
fn who_writes_before_a_note_is_blocked_is_read_by_the_stand_in_at_once() {
    for begun in [says("The code"), tells(false)] {
        let steps = vec![BlockedAsTheyWrite(begun), Says(says("At 4."))];
        let ran = speak_on(on_news(), ari(false), LATER, vec![], steps);
        assert_eq!(ran.answered, [STEP, STEP]);
        assert!(ran.history.last().unwrap().text().starts_with("At 4."));
        let said = format!("{:?}", ran.history);
        assert_eq!(said.matches("and this").count(), 1);
        assert!(!said.contains("The code"));
    }
}

#[test]
fn who_writes_into_news_has_waited_since_they_wrote() {
    let waited_since = |turn| {
        let input = json!({"cmd": "slow, then they write"});
        let steps = vec![
            Says(calls("", &[("s1", "shell", input)])),
            Says(says("At 4.")),
        ];
        let ran = speak_on(turn, ari(false), LATER, vec![], steps);
        let wait = ran.history.iter().filter_map(|m| m.wait).next_back();
        wait.unwrap().since_ms
    };
    assert_eq!(waited_since(on_news()), BEGAN + 1_000);
    // Somebody who already waited still has since they first wrote.
    assert_eq!(waited_since(news_for_who_waits()), BEGAN);
}

#[test]
fn what_it_thinks_goes_on_in_a_group_or_when_somebody_there_had_asked() {
    let group = Waiting {
        who: None,
        ..ari(false)
    };
    // What a turn with news was about to do is asked about first.
    let turns = [
        (on_news(), group, Some(Says(says("SEND")))),
        (news_for_who_waits(), ari(false), Some(Says(says("SEND")))),
        (CancelToken::new(), ari(false), None),
    ];
    for (turn, waiting, question) in turns {
        let work = ThinksAsTheyWrite(Box::new(Says(calls("", &[shell("s1")]))));
        let steps = [Some(work), question, Some(Says(says("At 4.")))];
        let steps = steps.into_iter().flatten().collect();
        let ran = speak_on(turn, waiting, LATER, vec![], steps);
        assert_eq!(names(&ran), ["shell"]);
    }
    // Nor does a question about news they wrote over, which may hold a warning.
    let question = ThinksAsTheyWrite(Box::new(Says(says("SEND NOW"))));
    let steps = vec![SaysAsTheyWrite(tells(true)), question];
    let ran = speak_on(on_news(), ari(true), LATER, vec![], steps);
    assert_eq!(reached(&ran), ["The code is 4711."]);
}

#[test]
fn who_wrote_over_a_note_is_answered_by_the_request_their_word_went_beside() {
    for streams in [false, true] {
        for word in words_with_more(streams) {
            let answer = OnceWordBegan(Box::new(Says(says("At 4."))));
            let steps = vec![thinks_about_a_note(), answer];
            let ran = speak_on(on_news(), ari(streams), SOON, vec![Says(word)], steps);
            assert_eq!(reached(&ran), ["Checking the timetable.", "At 4."]);
            assert_eq!(ran.answered, [WORD, STEP]);
        }
    }
}

/// The word told them that it is still to come, so it goes out once it is read over what they wrote.
#[test]
fn a_promised_answer_they_wrote_over_is_sent_once_it_still_goes() {
    for streams in [false, true] {
        for goes in ["SEND", "SEND NOW"] {
            let answer = OnceWordBegan(Box::new(TakenAsTheyWrite(says("At 4."))));
            let steps = vec![thinks_about_a_note(), answer, Says(says(goes))];
            let word = vec![Says(words_with_more(streams).remove(0))];
            let ran = speak_on(on_news(), ari(streams), SOON, word, steps);
            assert_eq!(reached(&ran), ["Checking the timetable.", "At 4."]);
            assert_eq!(ran.answered, [WORD, STEP, STEP]);
        }
    }
}

/// Let go as soon as it may be.
fn stuck(waiting: Waiting) -> Waiting {
    Waiting {
        lets_go_after: Some(Duration::from_millis(5)),
        ..waiting
    }
}

#[test]
fn a_hung_request_is_let_go_once_there_is_something_to_read() {
    let group = || Waiting {
        who: None,
        ..ari(false)
    };
    for waiting in [ari(false), ari(true), group()] {
        for turn in [CancelToken::new, news_for_who_waits] {
            // The one asked next hangs too.
            let hangs = || ThinksAsTheyWrite(Box::new(Silence));
            let steps = vec![hangs(), hangs(), Says(says("At 4."))];
            let ran = speak_on(turn(), stuck(waiting.clone()), LATER, vec![], steps);
            assert!(ran.history.last().unwrap().text().starts_with("At 4."));
            let said = format!("{:?}", ran.history);
            assert_eq!(said.matches("and this").count(), 2);
        }
    }
}

#[test]
fn a_hung_request_beside_a_word_is_let_go_too() {
    for (streams, end) in chats() {
        let word = Says(words_with_more(streams).remove(0));
        let hangs = ThinksAsTheyWrite(Box::new(Silence));
        let hangs = OnceWordBegan(Box::new(AWhileLater(Box::new(hangs))));
        let mut steps = vec![hangs, Says(tells(streams))];
        steps.extend(end);
        let ran = speak(stuck(ari(streams)), SOON, vec![word], steps);
        let out = ["Checking the timetable.", "The code is 4711."];
        assert_eq!(reached(&ran), out);
    }
}

/// The line hangs, and so does the step that a look-up let the turn ask for meanwhile.
#[test]
fn a_hung_line_and_the_hung_step_after_a_look_up_are_let_go_too() {
    let line = Hangs(vec![ModelEvent::TextDelta("Checking".into())]);
    let hangs = ThinksAsTheyWrite(Box::new(Silence));
    let looks = OnceAsked(1, Box::new(look_up("l1")));
    let steps = vec![looks, hangs, Says(tells(false)), Says(rest())];
    let ran = speak(stuck(ari(false)), SOON, vec![line], steps);
    assert_eq!(reached(&ran), ["The code is 4711."]);
    assert_eq!(ran.hung, [1]);
    let said = format!("{:?}", ran.history);
    assert_eq!(said.matches("and this").count(), 1);
}

/// Each time counts once, and the line that hung was a try: there are two.
#[test]
fn a_line_and_the_request_beside_it_that_hang_together_count_as_one() {
    let line = || Hangs(vec![ModelEvent::TextDelta("Checking".into())]);
    let hangs = |lines| {
        let hangs = ThinksAsTheyWrite(Box::new(Silence));
        OnceAsked(lines, Box::new(hangs))
    };
    let steps = vec![hangs(1), hangs(2), Says(tells(false)), Says(rest())];
    let ran = speak(stuck(ari(false)), SOON, vec![line(), line()], steps);
    assert_eq!(ran.hung, [1, 2]);
    assert_eq!(reached(&ran), ["The code is 4711."]);
}

/// A provider can fall silent in the middle of an answer or of a call, before they see any of it.
#[test]
fn a_request_that_hangs_once_begun_before_they_see_any_of_it_is_let_go() {
    let half = || says("The code is");
    // A word is due there some day, so the request has a thread of its own, or never.
    for who in [Some("Ari".to_string()), None] {
        for (streams, sense, begun) in [
            (false, "teams", half()),
            (false, "imessage", half()),
            (false, "imessage", tells(false)),
            (true, "teams", tells(false)),
        ] {
            let waiting = Waiting {
                who: who.clone(),
                sense: sense.into(),
                ..stuck(ari(streams))
            };
            let steps = vec![HangsOnceBegun(begun), Says(says("At 4."))];
            let ran = speak(waiting, LATER, vec![], steps);
            assert!(ran.history.last().unwrap().text().starts_with("At 4."));
            assert!(!format!("{:?}", ran.history).contains("The code is"));
            let out: &[&str] = if streams { &["At 4."] } else { &[] };
            assert_eq!(reached(&ran), out);
        }
    }
}

/// Else a model that is only slow would never get to its answer while they keep writing.
#[test]
fn each_hung_request_in_a_row_gets_longer_whatever_words_they_got_meanwhile() {
    let hangs = |sent| {
        let hangs = ThinksAsTheyWrite(Box::new(Silence));
        OnceCalled(sent, Box::new(hangs))
    };
    let word = || Says(words_with_more(false).remove(0));
    let answer = OnceAsked(3, Box::new(Says(tells(false))));
    let steps = vec![hangs(1), hangs(2), answer, Says(rest())];
    let words = vec![word(), word(), word()];
    let ran = speak(stuck(ari(false)), SOON, words, steps);
    assert_eq!(ran.hung, [1, 2]);
}

#[test]
fn a_silent_request_goes_on_while_there_is_nothing_to_read() {
    let steps = vec![SaysSlowly(SOON, says("At 4."))];
    let ran = speak(stuck(ari(false)), LATER, vec![], steps);
    assert_eq!(ran.answered, [STEP]);
}

/// However long it may be silent: what it would say was written without knowing of that answer.
#[test]
fn a_request_is_asked_again_at_once_when_they_were_answered_beside_it() {
    let waiting = Waiting {
        lets_go_after: Some(LATER),
        ..ari(false)
    };
    let steps = vec![HangsAsTheyAreAnswered, Says(rest())];
    let ran = speak(waiting, LATER, vec![], steps);
    assert_eq!(reached(&ran), Vec::<String>::new());
    assert!(format!("{:?}", ran.history).contains("sent beside you"));
}

/// What reached them, in order.
fn reached(ran: &Ran) -> Vec<String> {
    let sent = ran.calls.iter().filter(|(name, _)| name == "send_message");
    let sent = sent.map(|(_, input)| input["text"].as_str().unwrap().to_string());
    match ran.shown.is_empty() {
        true => sent.collect(),
        false => (ran.shown.split("\n\n"))
            .map(|said| said.trim_end_matches(STEP_END).to_string())
            .collect(),
    }
}

/// The news as a message to them, in a chat that shows text as it is written and in one that
/// doesn't.
fn tells(streams: bool) -> Vec<ModelEvent> {
    let input = json!({"sense": "teams", "conversation_id": "c1", "text": "The code is 4711."});
    match streams {
        true => says("The code is 4711."),
        false => calls("", &[("w", "send_message", input)]),
    }
}

/// Whether the chat shows text as it is written, and the last step there, which a send needs.
fn chats() -> [(bool, Vec<Answer>); 2] {
    [(true, vec![]), (false, vec![Says(rest())])]
}

#[test]
fn a_question_about_news_is_not_cut_short_for_a_word() {
    for (streams, end) in chats() {
        let within = Duration::from_millis(300);
        let mut steps = vec![
            SaysAsTheyWrite(tells(streams)),
            SaysSlowly(within, says("SEND")),
        ];
        steps.extend(end);
        let ran = speak_on(on_news(), ari(streams), within, vec![], steps);
        assert_eq!(reached(&ran), ["The code is 4711."]);
        assert!(ran.answered.iter().all(|a| *a == STEP));
    }
}

/// Also when they write on while it is asked, and the word has long been due.
#[test]
fn a_warning_is_not_held_up_by_a_word() {
    for (streams, end) in chats() {
        let mut steps = vec![
            SaysAsTheyWrite(tells(streams)),
            SaysAsTheyWrite(says("SEND")),
            SaysAsTheyWrite(says("SEND NOW")),
        ];
        // What they wrote last is answered after it.
        let after = if streams {
            vec![]
        } else {
            vec![Says(says("Here."))]
        };
        steps.extend(end);
        let ran = speak_on(on_news(), ari(streams), Duration::ZERO, after, steps);
        assert_eq!(reached(&ran)[0], "The code is 4711.");
        assert_eq!(ran.answered[..3], [STEP; 3]);
    }
}

#[test]
fn who_waits_for_an_answer_gets_a_word_and_news_is_still_asked_about() {
    for (streams, end) in chats() {
        for goes in [true, false] {
            let turn = CancelToken::new();
            turn.opens_with_news();
            let mut steps = vec![Silence, SaysAsTheyWrite(tells(streams))];
            let out: &[&str] = if goes {
                steps.push(Says(says("SEND")));
                &["Checking the timetable.", "The code is 4711."]
            } else {
                steps.push(Says(says("NO_REPLY")));
                &["Checking the timetable."]
            };
            if goes {
                steps.extend(end.iter().map(|_| Says(rest())));
            }
            let words = vec![Says(says("Checking the timetable."))];
            let ran = speak_on(turn, ari(streams), SOON, words, steps);
            assert_eq!(reached(&ran), out);
            assert_eq!(ran.answered[..3], [WORD, STEP, STEP]);
        }
    }
}

#[test]
fn news_is_still_held_up_after_a_word_to_who_waits() {
    for (streams, end) in chats() {
        let turn = CancelToken::new();
        turn.opens_with_news();
        let mut steps = vec![
            SaysAsTheyWrite(tells(streams)),
            Says(says("AGAIN")),
            Silence,
            SaysAsTheyWrite(tells(streams)),
            Says(says("SEND NOW")),
        ];
        steps.extend(end);
        let words = vec![Says(says("Checking the timetable."))];
        // The word has to come in the silence, so the steps before it mustn't use up its time.
        let ran = speak_on(turn, ari(streams), UNHURRIED, words, steps);
        assert_eq!(
            reached(&ran),
            ["Checking the timetable.", "The code is 4711."]
        );
        let again = ran.read.iter().filter(|r| r.contains("over it 2 times"));
        assert_eq!(again.count(), 1, "{:#?}", ran.read);
    }
}

/// A stop may be in what they wrote, so the word is written again, and never waits as the answer.
/// It is given up like any other that doesn't come, so one who writes on holds up no news.
#[test]
fn a_word_they_wrote_over_is_not_sent() {
    for (streams, end) in chats() {
        let turn = || {
            let turn = CancelToken::new();
            turn.opens_with_news();
            turn
        };
        let over = || SaysAsTheyWrite(says("Fetching the code."));
        let words = vec![over(), Says(says("All right, not here."))];
        let steps = vec![Says(rest())];
        let ran = speak_on(turn(), ari(streams), Duration::ZERO, words, steps);
        assert_eq!(reached(&ran), ["All right, not here."]);
        assert_eq!(ran.answered, [WORD, WORD, STEP]);

        let mut steps = vec![Says(tells(streams))];
        steps.extend(end);
        let words = vec![over(), over()];
        let ran = speak_on(turn(), ari(streams), Duration::ZERO, words, steps);
        assert_eq!(reached(&ran), ["The code is 4711."]);
        assert_eq!(ran.answered[..3], [WORD, WORD, STEP]);
    }
}

/// The step after it sees what went out, so it is said once, and the rest of the news still comes.
#[test]
fn a_word_that_is_the_warning_goes_out_once_and_the_rest_of_the_news_follows() {
    let warning = "Get out of the cabin now: the gas in there is dangerous.";
    for (streams, end) in chats() {
        let turn = CancelToken::new();
        turn.opens_with_news();
        let mut steps = vec![Says(tells(streams))];
        steps.extend(end);
        let words = vec![Says(says(warning))];
        let ran = speak_on(turn, ari(streams), Duration::ZERO, words, steps);
        assert_eq!(reached(&ran), [warning, "The code is 4711."]);
        assert_eq!(ran.answered[..2], [WORD, STEP]);
        let all = serde_json::to_string(&ran.history).unwrap();
        let at = |text: &str| all.find(text).unwrap();
        assert!(at(warning) < at("The code is 4711."));
    }
}

#[test]
fn a_word_beside_news_is_asked_to_leave_the_news_unless_it_is_a_warning() {
    let (waiting, wait) = (ari(false), Wait::since(0));
    let plain = waiting.ask(6_000, &wait, false, true, &[]);
    assert!(plain.contains("the whole answer if nothing is left") && plain.contains("call rest"));
    let beside = waiting.ask(6_000, &wait, true, false, &[]);
    assert!(beside.contains(ASKED) && beside.contains("handed you stays out of it"));
    assert!(beside.contains("could be hurt by reading it a few seconds later"));
    assert!(beside.contains("asked for no answer") && beside.contains("call rest"));
    assert!(!beside.contains("whole answer") && !beside.contains("MORE:"));
    let goes_on = waiting.ask(6_000, &wait, true, true, &[]);
    assert!(goes_on.contains("handed you stays out of it") && goes_on.contains("MORE:"));
}

/// It is written before the question is thought through, so it can't be what settles it (#6575).
#[test]
fn a_word_is_asked_to_settle_nothing() {
    for (news, goes_on) in [(false, true), (true, false), (true, true)] {
        let ask = ari(false).ask(6_000, &Wait::since(0), news, goes_on, &[]);
        assert!(ask.contains("has no yes or no in it, no leaning"), "{ask}");
        assert!(ask.contains("beyond looking"), "{ask}");
        assert!(ask.contains("could be hurt by reading it a few seconds later"));
    }
}

fn stops() -> Vec<ModelEvent> {
    vec![ModelEvent::Stop(StopReason::EndTurn)]
}

/// A word that leaves the answer to the request it was asked for beside, written out and sent.
fn words_with_more(streams: bool) -> Vec<Vec<ModelEvent>> {
    let text = "MORE: Checking the timetable.";
    let input = json!({"sense": "teams", "conversation_id": "c1", "text": text});
    let sent = calls("", &[("w", "send_message", input)]);
    match streams {
        true => {
            let chunks = ["MO", "RE", ":", " Checking", " the timetable."];
            let mut events: Vec<_> = chunks.map(|c| ModelEvent::TextDelta(c.into())).into();
            events.extend(stops());
            vec![says(text), events]
        }
        false => vec![says(text), sent],
    }
}

#[test]
fn a_word_isnt_sent_once_the_answer_has_begun() {
    for streams in [false, true] {
        let answer = OnceAsked(1, Box::new(Says(says("At 4."))));
        let ran = speak(ari(streams), SOON, vec![Silence], vec![answer]);
        assert!(ran.calls.is_empty());
        assert_eq!(ran.history.len(), 2);
        assert_eq!(ran.history[1].text(), "At 4.");
        assert_eq!(ran.answered, [STEP]);
        assert_eq!(ran.told, ["due", "from_turn"]);
        assert_eq!(ran.shown, if streams { "At 4." } else { "" });
    }
}

#[test]
fn the_answer_a_word_leaves_open_comes_from_the_request_that_was_already_running() {
    for streams in [false, true] {
        for word in words_with_more(streams) {
            let waiting = Waiting {
                thread: (!streams).then(|| "m-7".into()),
                ..ari(streams)
            };
            let answer = OnceWordBegan(Box::new(Says(says("At 4."))));
            let ran = speak(waiting, SOON, vec![Says(word)], vec![answer]);
            assert_eq!(reached(&ran), ["Checking the timetable.", "At 4."]);
            assert_eq!(ran.answered, [WORD, STEP]);
            assert!(!format!("{:?}", ran.history).contains("MORE"));
            assert_eq!(ran.told, ["due", "from_word_step"]);
            if !streams {
                assert_eq!(ran.calls[1].1["in_reply_to"], "m-7");
            }
        }
    }
}

/// Brings something to read with the first message to them.
#[derive(Debug, Default)]
struct BringsOnce(AtomicBool);

impl Brings for BringsOnce {
    fn with(&self, result: &str, _: &CancelToken) -> Option<String> {
        let first = !self.0.swap(true, Ordering::SeqCst);
        first.then(|| format!("{result}, and read this"))
    }
}

/// How often the agent read what [`BringsOnce`] brought.
fn brought(ran: &Ran) -> usize {
    format!("{:?}", ran.history)
        .matches("ok, and read this")
        .count()
}

/// The request beside the word was asked before there was this to read, so its answer would miss it.
#[test]
fn what_comes_back_with_a_word_is_read_before_the_answer_is_written() {
    let word = Says(words_with_more(false).remove(1));
    let steps = vec![Silence, Says(tells(false)), Says(rest())];
    let brings: Arc<dyn Brings> = Arc::new(BringsOnce::default());
    let turn = CancelToken::new();
    let ran = speak_with(
        |cfg| cfg.brings = Some(brings),
        turn,
        ari(false),
        SOON,
        vec![word],
        steps,
    );
    assert_eq!(names(&ran), ["send_message", "send_message"]);
    assert_eq!(brought(&ran), 1);
    let let_go = |(what, _): &(String, u64)| what == "let_go_more_to_read";
    assert!(ran.beside.iter().any(let_go), "{:?}", ran.beside);
}

/// They were told that an answer is coming, so a blank reply after the list isn't the end.
#[test]
fn an_answer_still_owed_after_the_list_is_asked_for_again_when_it_is_blank() {
    for blank in [stops(), rest()] {
        let word = Says(words_with_more(false).remove(1));
        let steps = vec![Silence, Says(blank), Says(tells(false)), Says(rest())];
        let brings: Arc<dyn Brings> = Arc::new(BringsOnce::default());
        let turn = CancelToken::new();
        let ran = speak_with(
            |cfg| cfg.brings = Some(brings),
            turn,
            ari(false),
            SOON,
            vec![word],
            steps,
        );
        assert_eq!(reached(&ran).len(), 2);
    }
}

/// Work sent off beside a message doesn't wait for it, and a turn that was stopped reads nothing.
#[test]
fn what_comes_back_with_a_message_waits_for_the_calls_beside_it() {
    let stop = ("s", "shell", json!({"command": "stop"}));
    let list = [word("w", false), stop, ("r", "rest", json!({}))];
    let steps = vec![Says(calls("", &list))];
    let brings = Arc::new(BringsOnce::default());
    let given = Some(Arc::clone(&brings) as Arc<dyn Brings>);
    let hour = Duration::from_secs(3600);
    let turn = CancelToken::new();
    let ran = speak_with(
        |cfg| cfg.brings = given,
        turn,
        ari(false),
        hour,
        Vec::new(),
        steps,
    );
    assert_eq!(names(&ran)[0], "send_message");
    assert!(!brings.0.load(Ordering::SeqCst));
    assert_eq!(brought(&ran), 0);
}

/// An agent that answers and rests in one step hasn't read what its answer brought back.
#[test]
fn a_rest_beside_a_message_waits_until_what_came_back_is_read() {
    for nothing_to_read in [false, true] {
        let whole = calls("", &[word("w", false), ("r", "rest", json!({}))]);
        let mut steps = vec![Says(whole)];
        if !nothing_to_read {
            steps.extend([Says(tells(false)), Says(rest())]);
        }
        let brings: Arc<dyn Brings> = Arc::new(BringsOnce(AtomicBool::new(nothing_to_read)));
        let hour = Duration::from_secs(3600);
        let turn = CancelToken::new();
        let ran = speak_with(
            |cfg| cfg.brings = Some(brings),
            turn,
            ari(false),
            hour,
            Vec::new(),
            steps,
        );
        let more = usize::from(!nothing_to_read);
        assert_eq!(brought(&ran), more);
        assert_eq!(reached(&ran).len(), 1 + more);
        // A second rest in one turn fails, so the first mustn't have run.
        let history = format!("{:?}", ran.history);
        assert_eq!(history.matches("you hadn't read").count(), more);
    }
}

/// Nothing to read, but they write while that is being found out.
#[derive(Debug)]
struct TheyWriteMeanwhile(CancelToken);

impl Brings for TheyWriteMeanwhile {
    fn with(&self, _: &str, _: &CancelToken) -> Option<String> {
        self.0.steer_said("and this", Vec::new(), BEGAN);
        None
    }
}

#[test]
fn a_rest_that_waited_for_something_to_read_sees_what_they_wrote_meanwhile() {
    let whole = calls("", &[word("w", false), ("r", "rest", json!({}))]);
    let steps = vec![Says(whole), Says(rest())];
    let turn = CancelToken::new();
    let brings: Arc<dyn Brings> = Arc::new(TheyWriteMeanwhile(turn.clone()));
    let hour = Duration::from_secs(3600);
    let ran = speak_with(
        |cfg| cfg.brings = Some(brings),
        turn,
        ari(false),
        hour,
        Vec::new(),
        steps,
    );
    assert!(ran.read.iter().any(|read| read.contains("and this")));
}

/// A look-up brings them nothing, so they still wait for the word that was under way, and no second
/// one is asked for.
#[test]
fn a_word_under_way_goes_out_when_the_reply_beside_it_is_only_work() {
    for streams in [false, true] {
        let more = Says(words_with_more(streams).remove(0));
        let words = vec![OnceStepsAsked(2, Box::new(more))];
        let look_up = OnceAsked(1, Box::new(look_up("l1")));
        let ran = speak(
            ari(streams),
            SOON,
            words,
            vec![look_up, OnceWordBegan(Box::new(Says(says("At 4."))))],
        );
        let all: &[&str] = &["look_up", "send_message", "send_message"];
        assert_eq!(names(&ran), all[..if streams { 1 } else { 3 }]);
        assert_eq!(reached(&ran)[0], "Checking the timetable.");
        assert_eq!(ran.answered, [STEP, WORD, STEP]);
        assert_eq!(ran.told, ["due", "from_word_step"]);
    }
}

fn look_up(id: &str) -> Answer {
    Says(calls(
        "",
        &[(id, "look_up", json!({"for": "the timetable"}))],
    ))
}

/// What each message of a turn's history did, in order: words, calls and results.
fn went(ran: &Ran) -> Vec<String> {
    let blocks = ran.history.iter().skip(1).flat_map(|m| {
        let person = m.role == Role::User;
        m.content.iter().filter_map(move |block| match block {
            ContentBlock::Text { text, .. } if !person => Some(text.clone()),
            ContentBlock::ToolUse { name, input, .. } => match input["text"].as_str() {
                Some(text) => Some(text.into()),
                None => Some(name.clone()),
            },
            _ => None,
        })
    });
    blocks.collect()
}

/// The look-up runs, and the step after it is asked for, before the line is there at all (#6716).
#[test]
fn a_look_up_and_the_step_after_it_start_while_the_line_is_written() {
    for streams in [false, true] {
        let more = Says(words_with_more(streams).remove(0));
        let line = OnceCalled(1, Box::new(OnceStepsAsked(2, Box::new(more))));
        let steps = vec![
            OnceAsked(1, Box::new(look_up("l1"))),
            OnceWordBegan(Box::new(Says(says("At 4.")))),
        ];
        let ran = speak(ari(streams), SOON, vec![line], steps);
        assert_eq!(reached(&ran), ["Checking the timetable.", "At 4."]);
        assert_eq!(ran.answered, [STEP, WORD, STEP]);
        // As it happened: the look-up's result was there before the line was.
        let order = went(&ran);
        let all = ["look_up", "Checking the timetable.", "At 4."];
        assert_eq!(order[..3], all.map(String::from));
        // The step that was asked before the line was there leaves it to that.
        assert!(ran.read.iter().any(|end| end.contains("being written")));
        assert!(!format!("{:?}", ran.history).contains("being written"));
        // Made ahead, it is still one call to its hooks.
        assert_eq!(ran.hooked, ["preToolUse", "postToolUse"]);
    }
}

/// Nothing comes back for it, so the look-up, the step after it and the answer go on alone.
#[test]
fn a_line_that_never_comes_holds_nothing_back() {
    for streams in [false, true] {
        for line in [
            Silence,
            Hangs(vec![ModelEvent::TextDelta("MORE: Che".into())]),
        ] {
            let waiting = Waiting {
                word_late: None,
                ..ari(streams)
            };
            let steps = vec![
                OnceAsked(1, Box::new(look_up("l1"))),
                look_up("l2"),
                Says(says("At 4.")),
            ];
            let ran = speak(waiting, SOON, vec![line], steps);
            assert_eq!(went(&ran), ["look_up", "look_up", "At 4."]);
            assert!(!format!("{:?}{}", ran.history, ran.shown).contains("Che"));
        }
    }
}

/// It changes something, so it would be wrong beside a line that is all there is to say. Nothing has
/// come back for the line, so that one gives way and is asked for again.
#[test]
fn a_change_waits_for_no_line_that_its_provider_has_not_begun() {
    for streams in [false, true] {
        let waiting = Waiting {
            word_late: None,
            ..ari(streams)
        };
        let steps = vec![
            OnceAsked(1, Box::new(Says(calls("", &[shell("s1")])))),
            OnceAsked(2, Box::new(OnceWordBegan(Box::new(Says(says("At 4.")))))),
        ];
        let words = vec![Silence, Says(words_with_more(streams).remove(0))];
        let ran = speak(waiting, SOON, words, steps);
        assert_eq!(
            went(&ran)[..3],
            ["shell", "Checking the timetable.", "At 4."]
        );
    }
}

#[test]
fn a_change_waits_for_a_line_that_is_on_its_way() {
    for streams in [false, true] {
        for (line, ran_it) in [
            (words_with_more(streams).remove(0), true),
            (says("At 4."), false),
        ] {
            let line = Heard(Box::new(OnceStepsBegan(1, Box::new(Says(line)))));
            let steps = vec![
                OnceAsked(1, Box::new(Says(calls("", &[shell("s1")])))),
                Says(rest()),
            ];
            let ran = speak(ari(streams), A_WHILE, vec![line], steps);
            assert_eq!(names(&ran).contains(&"shell"), ran_it);
            assert_ne!(went(&ran)[0], "shell");
        }
    }
}

/// The line was the whole answer, so what was looked up for another is let go and told to nobody.
#[test]
fn a_look_up_under_way_ends_with_the_line_that_was_the_answer() {
    for streams in [false, true] {
        let line = OnceCalled(1, Box::new(Says(says("At 4."))));
        let goes_on = calls("", &[("l1", "look_up", json!({"for": "ever"}))]);
        let steps = vec![OnceAsked(1, Box::new(Says(goes_on))), Says(rest())];
        let ran = speak(ari(streams), SOON, vec![line], steps);
        assert_eq!(reached(&ran), ["At 4."]);
        assert!(!went(&ran).contains(&"look_up".to_string()));
    }
}

#[derive(Debug)]
struct SaidOnce;

impl Remind for SaidOnce {
    fn before(&self, _: &ToolCall, seen: &[&ContentBlock]) -> Option<String> {
        let told = format!("{seen:?}").contains("not on the web");
        (!told).then(|| "not on the web".into())
    }
}

/// What it asks leaves the machine, so what they said about that is read before it, line or none.
#[test]
fn a_web_search_waits_for_what_there_is_to_read_first() {
    for streams in [false, true] {
        for reminds in [false, true] {
            let turn = CancelToken::new();
            let unread = Arc::new(AtomicBool::new(!reminds));
            let asks_it = Arc::clone(&unread);
            turn.before_changes(move || asks_it.load(Ordering::SeqCst));
            let asks = calls("", &[("w1", "web_look", json!({"for": "her name"}))]);
            let steps = vec![
                OnceAsked(1, Box::new(Says(asks))),
                Reads(
                    unread,
                    Box::new(OnceAsked(
                        2,
                        Box::new(OnceWordBegan(Box::new(Says(says("I'd rather ask you."))))),
                    )),
                ),
            ];
            let waiting = Waiting {
                word_late: None,
                ..ari(streams)
            };
            let set = |cfg: &mut TurnConfig| {
                cfg.remind = reminds.then(|| Arc::new(SaidOnce) as Arc<dyn Remind>);
            };
            let words = vec![Silence, Says(words_with_more(streams).remove(0))];
            let ran = speak_with(set, turn, waiting, SOON, words, steps);
            assert!(!names(&ran).contains(&"web_look"));
            let said = ["web_look", "Checking the timetable.", "I'd rather ask you."];
            assert_eq!(went(&ran)[..3], said);
        }
    }
}

#[test]
fn a_web_search_after_other_look_ups_waits_for_what_came_during_them() {
    for streams in [false, true] {
        let (turn, asked) = (CancelToken::new(), AtomicUsize::new(0));
        let unread = Arc::new(AtomicBool::new(true));
        let asks_it = Arc::clone(&unread);
        // Nothing when the turn first asks, which is before any of them.
        turn.before_changes(move || {
            asked.fetch_add(1, Ordering::SeqCst) > 0 && asks_it.load(Ordering::SeqCst)
        });
        let asks = calls(
            "",
            &[
                ("l1", "look_up", json!({})),
                ("w1", "web_look", json!({"for": "her name"})),
            ],
        );
        let steps = vec![
            OnceAsked(1, Box::new(Says(asks))),
            Reads(unread, Box::new(Says(says("I'd rather ask you.")))),
        ];
        let line = OnceStepsAsked(2, Box::new(Says(words_with_more(streams).remove(0))));
        let set = |cfg: &mut TurnConfig| cfg.max_parallel_reads = 1;
        let ran = speak_with(set, turn, ari(streams), SOON, vec![line], steps);
        assert!(names(&ran).contains(&"look_up"));
        assert!(!names(&ran).contains(&"web_look"));
    }
}

/// What a look-up beside a line may bring is what the chat has left after the message that asks for
/// it and the look-ups before it, as in turn.
#[test]
fn look_ups_beside_a_line_get_the_room_the_chat_has_left() {
    let file = |id| (id, "look_up", json!({"size": 1_200}));
    for (thought, asked, whole) in [
        (0, vec![file("l1")], vec![true]),
        (0, vec![file("l1"), file("l2")], vec![true, false]),
        (900, vec![file("l1")], vec![false]),
    ] {
        let mut asks = calls("", &asked);
        let thinking = ContentBlock::Thinking {
            provider: "synthetic".into(),
            thinking: "y".repeat(thought),
            signature: None,
        };
        asks.insert(0, ModelEvent::Block(thinking));
        let steps = vec![
            OnceAsked(1, Box::new(Says(asks))),
            OnceWordBegan(Box::new(Says(says("At 4.")))),
        ];
        // The next step is asked for beside the line only once every look-up is back.
        let line = OnceStepsAsked(2, Box::new(Says(words_with_more(false).remove(0))));
        let set = |cfg: &mut TurnConfig| cfg.max_parallel_reads = 1;
        let ran = speak_with(set, CancelToken::new(), ari(false), SOON, vec![line], steps);
        let results = ran.history.iter().flat_map(|m| &m.content);
        let came_whole: Vec<_> = results
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(content.contains(&"x".repeat(1_200)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            came_whole[..whole.len()],
            whole,
            "{thought} {:?}",
            went(&ran)
        );
    }
}

/// It knew nothing of the look-up beside it, so its `rest` doesn't end the turn.
#[test]
fn a_line_that_rests_leaves_the_step_after_a_look_up_to_answer() {
    for streams in [false, true] {
        let line = OnceStepsAsked(2, Box::new(Says(rest())));
        let steps = vec![
            OnceAsked(1, Box::new(look_up("l1"))),
            OnceWordBegan(Box::new(Says(says("At 4.")))),
        ];
        let ran = speak(ari(streams), SOON, vec![line], steps);
        assert_eq!(went(&ran), ["look_up", "At 4."]);
    }
}

/// A line asked for before they wrote again isn't one on what they wrote.
#[test]
fn what_they_write_during_a_look_up_ends_the_line_beside_it() {
    for streams in [false, true] {
        let asks = calls(
            "",
            &[("l1", "look_up", json!({"cmd": "slow, then they write"}))],
        );
        let steps = vec![
            OnceAsked(1, Box::new(Says(asks))),
            OnceAsked(2, Box::new(OnceWordBegan(Box::new(Says(says("At 4.")))))),
        ];
        let words = vec![Silence, Says(words_with_more(streams).remove(0))];
        let waiting = Waiting {
            word_late: None,
            ..ari(streams)
        };
        let ran = speak(waiting, SOON, words, steps);
        assert_eq!(
            went(&ran)[..3],
            ["look_up", "Checking the timetable.", "At 4."]
        );
        assert!(format!("{:?}", ran.history).contains("and this"));
    }
}

/// The word can't know what the request beside it has begun, so its `rest` ends neither.
#[test]
fn a_word_that_rests_leaves_what_the_other_request_began() {
    let rests = || vec![OnceStepsBegan(1, Box::new(Says(rest())))];
    for streams in [false, true] {
        let work = OnceAsked(1, Box::new(look_up("l1")));
        let ran = speak(ari(streams), SOON, rests(), vec![work, Says(rest())]);
        assert_eq!(names(&ran), ["look_up"]);

        let answer = OnceAsked(1, Box::new(SaysSlowly(SLOW, says("At 4."))));
        let ran = speak(ari(streams), SOON, rests(), vec![answer]);
        assert_eq!(ran.history.last().unwrap().text(), "At 4.");

        // The next request reads what the word said, and does the work that is still to do.
        let said = calls("Noted.", &[("r1", "rest", json!({}))]);
        let words = vec![Heard(Box::new(OnceStepsBegan(1, Box::new(Says(said)))))];
        let work = || Says(calls("", &[shell("s1")]));
        let steps = vec![OnceAsked(1, Box::new(work())), work(), Says(rest())];
        let ran = speak(ari(streams), A_WHILE, words, steps);
        assert_eq!(reached(&ran), ["Noted."]);
        assert_eq!(
            names(&ran).iter().filter(|name| **name == "shell").count(),
            1
        );
    }
}

/// The news had opened the turn, so a step that says nothing would end it with their message unread.
#[test]
fn who_writes_into_a_turn_with_news_is_answered_after_a_word_that_rests() {
    let more = "MORE: Checking the timetable.";
    for said in ["", more] {
        let word_rests = calls(said, &[("r1", "rest", json!({}))]);
        let steps = vec![
            thinks_about_a_note(),
            Silence,
            Says(calls("", &[word("w2", false)])),
            Says(rest()),
        ];
        let ran = speak_on(on_news(), ari(false), SOON, vec![Says(word_rests)], steps);
        assert_eq!(reached(&ran), ["on it"], "{said}");
    }
}

/// The answer is there, so nobody waits for a line that says it is coming.
#[test]
fn an_answer_that_is_ready_goes_out_without_a_word() {
    let beside_word = |answer| OnceAsked(1, Box::new(Says(answer)));
    let answer = || {
        (
            "w",
            "send_message",
            json!({"sense": "teams", "conversation_id": "c1", "text": "At 4."}),
        )
    };
    let sent = || calls("", &[answer()]);
    let and_work = || calls("", &[shell("s1"), answer()]);
    for (streams, reply) in [
        (false, says("At 4.")),
        (true, says("At 4.")),
        (false, sent()),
        (true, sent()),
        (false, and_work()),
        // They read this as it is written, so it is their first word.
        (true, calls("At 4.", &[shell("s1")])),
    ] {
        let what = format!("{streams} {reply:?}");
        let mut steps = vec![beside_word(reply)];
        if what.contains("ToolUse") {
            steps.push(Says(rest()));
        }
        let ran = speak(ari(streams), SOON, vec![Silence], steps);
        // Where text isn't shown live, the chat sends the turn's last words itself.
        let last = ran.history.last().unwrap().text();
        assert_eq!(reached(&ran).first().unwrap_or(&last), "At 4.", "{what}");
        assert_eq!(ran.told, ["due", "from_turn"], "{what}");
        // That it was asked for, and how long for nothing, is on record all the same.
        let [request] = &ran.requested[..] else {
            panic!("{what}: {:?}", ran.requested);
        };
        assert!(request.attrs["let_go_after_ms"].is_u64(), "{what}");
        assert!(!request.attrs.contains_key("first_byte_ms"), "{what}");
    }
}

/// A reply that won't reach them is no reason to drop the line that would.
#[test]
fn a_word_goes_out_beside_a_reply_that_reaches_nobody() {
    let label = "[Answered by other/model, because a safety check stopped our/model.]";
    let mut label_then_thought = says("\nNO_REPLY");
    let thought = ModelEvent::Block(ContentBlock::Thinking {
        provider: "test".into(),
        thinking: "Nothing more is due.".into(),
        signature: None,
    });
    label_then_thought.splice(0..0, [ModelEvent::TextDelta(label.into()), thought]);
    let mut with_call = calls("Let me see.", &[("l1", "look_up", json!({}))]);
    *with_call.last_mut().unwrap() = ModelEvent::Stop(StopReason::EndTurn);
    for (sent_before, reply) in [
        (false, says("NO_REPLY")),
        (false, says(label)),
        (false, label_then_thought),
        (false, with_call),
        // It sent them something before they wrote again, so without the line its text would be
        // handed back to it.
        (true, says("It leaves at 4.")),
    ] {
        let what = format!("{reply:?}");
        let line = SaysSlowly(SLOW, words_with_more(false).remove(0));
        let (words, steps, answer) = if sent_before {
            // What it sends takes the place of the first line.
            let words = vec![Silence, OnceStepsBegan(3, Box::new(line))];
            let steps = vec![
                OnceAsked(1, Box::new(Says(tells(false)))),
                SaysAsTheyWrite(calls("", &[("l1", "look_up", json!({}))])),
                OnceAsked(2, Box::new(Says(reply))),
            ];
            (words, steps, "It leaves at 4.")
        } else {
            let words = vec![OnceStepsBegan(1, Box::new(line))];
            let steps = vec![
                OnceAsked(1, Box::new(Says(reply))),
                OnceWordBegan(Box::new(Says(tells(false)))),
                Says(rest()),
            ];
            (words, steps, "The code is 4711.")
        };
        let ran = speak(ari(false), SOON, words, steps);
        let both = ["Checking the timetable.", answer];
        assert!(reached(&ran).ends_with(&both.map(String::from)), "{what}");
    }
}

/// Also where they wrote into a turn that had something to tell them, and nobody's news.
#[test]
fn a_word_for_who_wrote_into_a_turn_nobody_asked_for_is_written_to_its_end() {
    let turn = CancelToken::new();
    turn.opens_unasked();
    let more = Says(words_with_more(false).remove(0));
    let words = vec![OnceStepsAsked(3, Box::new(more))];
    let work = |id, words| {
        let call = calls("", &[(id, "look_up", json!({"cmd": "a second"}))]);
        OnceAsked(words, Box::new(Says(call)))
    };
    let steps = vec![
        thinks_about_a_note(),
        work("s1", 1),
        OnceWordBegan(Box::new(Says(says("At 4.")))),
    ];
    let ran = speak_on(turn, ari(false), SOON, words, steps);
    assert_eq!(names(&ran), ["look_up", "send_message", "send_message"]);
    assert_eq!(ran.answered, [STEP, WORD, STEP]);
}

/// The step began, but that isn't why these words didn't come.
#[test]
fn a_word_that_fails_is_asked_for_twice_at_most() {
    let fails = || Box::new(Fails(ModelError::Unavailable("busy".into())));
    let words = vec![OnceStepsBegan(1, fails()), OnceStepsBegan(2, fails())];
    let work = |id, words| {
        OnceAsked(
            words,
            Box::new(Says(calls("", &[(id, "look_up", json!({}))]))),
        )
    };
    let steps = vec![work("s1", 1), work("s2", 2), Says(rest())];
    let ran = speak(ari(false), SOON, words, steps);
    assert_eq!(names(&ran), ["look_up", "look_up"]);
    assert_eq!(ran.answered, [STEP; 3]);
    let failed = |e: &TelemetryEvent| e.attrs["failed_after_ms"].is_u64();
    assert!(ran.requested.len() == 2 && ran.requested.iter().all(failed));
}

#[test]
fn work_it_began_while_the_word_was_written_goes_on() {
    for streams in [false, true] {
        let word = Says(words_with_more(streams).remove(0));
        let work = OnceWordBegan(Box::new(Says(calls("", &[shell("s1")]))));
        let steps = vec![work, Says(rest())];
        let ran = speak(ari(streams), SOON, vec![word], steps);
        let all: &[&str] = &["send_message", "shell"];
        assert_eq!(names(&ran), all[usize::from(streams)..]);
        assert_eq!(ran.answered, [WORD, STEP, STEP]);
    }
}

/// The request that was running knew nothing of the word, so it would answer again.
#[test]
fn a_word_that_was_the_whole_answer_is_the_only_one() {
    for streams in [false, true] {
        let again = OnceWordBegan(Box::new(Says(says("Your train is at 4."))));
        let words = vec![Says(says("At 4."))];
        let ran = speak(ari(streams), SOON, words, vec![again, Says(rest())]);
        assert_eq!(reached(&ran), ["At 4."]);
        assert_eq!(names(&ran).len(), usize::from(!streams));
    }
}

#[test]
fn what_they_write_during_the_word_is_read_before_the_answer() {
    for streams in [false, true] {
        let word = SaysAsTheyWrite(words_with_more(streams).remove(0));
        // One request for each message, and neither is kept.
        let steps = vec![Silence, Silence, Says(rest())];
        let words = vec![word, Says(says("And the bus."))];
        let ran = speak(ari(streams), Duration::from_millis(150), words, steps);
        assert!(format!("{:?}", ran.history).contains("and this"));
        assert_eq!(ran.answered.last(), Some(&STEP));
    }
}

#[test]
fn a_stop_ends_both_requests() {
    let ran = speak(ari(false), SOON, vec![IsStopped], vec![Silence]);
    assert!(ran.calls.is_empty());
    assert!(ran.answered.is_empty());
}

fn blocked_for_now() -> ModelError {
    ModelError::RefusedForNow {
        category: "cyber".into(),
        fallback: Box::new(ModelFallback {
            from: "test-model".into(),
            to: "older-model".into(),
            answered: false,
            tried: Vec::new(),
            then: Vec::new(),
        }),
    }
}

#[test]
fn a_model_that_blocks_either_request_hands_the_turn_on() {
    let blocked = || Fails(blocked_for_now());
    for streams in [false, true] {
        let word = || Says(words_with_more(streams).remove(0));
        // Where text isn't shown live, it is handed back to be sent.
        let end = || (!streams).then(|| Says(rest()));
        // The stand-in's own request goes on beside the word too.
        let answer = OnceWordBegan(Box::new(Says(says("At 4."))));
        let ran = speak(
            ari(streams),
            SOON * 5,
            vec![word()],
            vec![blocked(), answer],
        );
        assert_eq!(ran.answered, [WORD, STEP]);
        let told = reached(&ran);
        assert_eq!(told.iter().filter(|m| m.contains("At 4.")).count(), 1);
        let late = OnceWordBegan(Box::new(blocked()));
        let mut steps = vec![late, Says(says("At 4."))];
        steps.extend(end());
        let ran = speak(ari(streams), SOON, vec![word()], steps);
        assert_eq!(ran.answered[..2], [WORD, STEP]);
    }
}

/// That many stand-ins were blocked too, and there is another.
fn blocked_again(stand_ins: usize) -> ModelError {
    let tried = (1..=stand_ins).map(|nth| ouro_core::exec::TriedModel {
        model: format!("stand-in-{nth}"),
        outcome: "cyber".into(),
        said: None,
    });
    ModelError::RefusedForNow {
        category: "cyber".into(),
        fallback: Box::new(ModelFallback {
            from: "test-model".into(),
            to: format!("stand-in-{}", stand_ins + 1),
            answered: false,
            tried: tried.collect(),
            then: Vec::new(),
        }),
    }
}

const TO_A_STAND_IN: (bool, bool) = (true, true);
const TO_THE_USUAL_MODEL: (bool, bool) = (false, true);

/// The line was nearly always overdue by then, and was asked for alone: the answer came about 5 s
/// later (#6778). Here the usual model never writes its own line, so waiting for that fails too.
#[test]
fn whoever_takes_over_starts_on_the_answer_at_once_with_an_overdue_word_beside_it() {
    // Stopped after 3, 5.5 and 9 s where a word is due after 2, a hundred times as fast.
    for stopped_after in [30, 55, 90].map(Duration::from_millis) {
        for streams in [false, true] {
            let blocked = After(stopped_after, Box::new(Fails(blocked_for_now())));
            let blocked = OnceAsked(1, Box::new(blocked));
            // A call waits for a word that its provider has heard.
            let work = OnceAsked(2, Box::new(Says(calls("", &[shell("s1")]))));
            let line = Says(words_with_more(streams).remove(0));
            let line = Heard(Box::new(OnceStepsBegan(1, Box::new(line))));
            let steps = vec![blocked, work, Says(rest())];
            let ran = speak(ari(streams), SOON, vec![Silence, line], steps);
            assert_eq!(ran.words_to, [TO_THE_USUAL_MODEL, TO_A_STAND_IN]);
            assert!(reached(&ran)[0].starts_with("Checking the timetable."));
            assert_eq!(names(&ran).last(), Some(&"shell"));
        }
    }
}

#[test]
fn a_stand_ins_answer_that_is_ready_before_its_word_goes_out_alone() {
    for streams in [false, true] {
        let blocked = OnceAsked(1, Box::new(Fails(blocked_for_now())));
        let answer = OnceAsked(2, Box::new(Says(says("At 4."))));
        let words = vec![Silence, Silence];
        let ran = speak(ari(streams), SOON, words, vec![blocked, answer]);
        assert_eq!(ran.words_to, [TO_THE_USUAL_MODEL, TO_A_STAND_IN]);
        assert!(ran.calls.is_empty());
        assert!(ran.history.last().unwrap().text().starts_with("At 4."));
        assert_eq!(ran.answered, [STEP]);
        assert_eq!(ran.told, ["due", "from_turn"]);
    }
}

/// A line that breaks off once another model takes over was no try: that one still gets a line
/// beside it, also where one had failed before.
#[test]
fn a_line_that_breaks_off_once_the_answer_is_handed_over_was_no_try() {
    let busy = || ModelError::Unavailable("busy".into());
    let line = Says(words_with_more(false).remove(0));
    let words = vec![
        Fails(busy()),
        BreaksOffOnceHandedOver(ModelEvent::TextDelta("Checking".into()), busy()),
        Heard(Box::new(OnceStepsBegan(1, Box::new(line)))),
    ];
    let blocked = OnceWordBegan(Box::new(Fails(blocked_for_now())));
    let work = OnceAsked(3, Box::new(Says(calls("", &[shell("s1")]))));
    let steps = vec![OnceAsked(2, Box::new(blocked)), work, Says(rest())];
    let ran = speak(ari(false), SOON, words, steps);
    let usual = TO_THE_USUAL_MODEL;
    assert_eq!(ran.words_to, [usual, usual, TO_A_STAND_IN]);
}

/// Whichever of its two requests is stopped, the next one gets both, the answer first.
#[test]
fn a_block_of_the_word_or_of_a_stand_in_has_the_next_one_start_on_the_answer() {
    let work = |words| OnceAsked(words, Box::new(Says(calls("", &[shell("s1")]))));
    let once_asked = |words, error| OnceAsked(words, Box::new(Fails(error)));
    for streams in [false, true] {
        let line = || Says(words_with_more(streams).remove(0));
        let first = || once_asked(1, blocked_for_now());
        let (usual, stand_in) = (TO_THE_USUAL_MODEL, TO_A_STAND_IN);
        for (words, mut steps, words_to) in [
            // The usual model's word.
            (
                vec![Fails(blocked_for_now()), line()],
                vec![Silence, work(2)],
                vec![usual, stand_in],
            ),
            // The stand-in's word.
            (
                vec![Silence, Fails(blocked_again(1)), line()],
                vec![first(), Silence, work(3)],
                vec![usual, stand_in, stand_in],
            ),
            // The answers of two stand-ins. Words that are ended for that don't count as tries.
            (
                vec![Silence, Silence, Silence, line()],
                vec![
                    first(),
                    once_asked(2, blocked_again(1)),
                    once_asked(3, blocked_again(2)),
                    work(4),
                ],
                vec![usual, stand_in, stand_in, stand_in],
            ),
        ] {
            steps.push(Says(rest()));
            let ran = speak(ari(streams), SOON, words, steps);
            assert_eq!(ran.words_to, words_to);
            assert!(
                ran.answered.starts_with(&[STEP, WORD]) || ran.answered.starts_with(&[WORD, STEP])
            );
            assert!(reached(&ran)[0].starts_with("Checking the timetable."));
            assert_eq!(names(&ran).last(), Some(&"shell"));
        }
    }
}

/// The usual model's word had to be repaired, and was then blocked.
#[test]
fn a_stand_in_gets_its_requests_repaired_once_one_had_to_be() {
    let invalid = Fails(ModelError::InvalidRequest("a stored block".into()));
    let line = Says(words_with_more(false).remove(0));
    let work = OnceAsked(3, Box::new(Says(calls("", &[shell("s1")]))));
    let words = vec![invalid, Fails(blocked_for_now()), line];
    let steps = vec![Silence, work, Says(rest())];
    let mut ran = speak(ari(false), SOON, words, steps);
    ran.repaired.sort();
    assert_eq!(ran.repaired, [(false, true), (true, false), (true, true)]);

    // An earlier step had to be, and the one that was blocked hadn't come to that.
    let invalid = Fails(ModelError::InvalidRequest("a stored block".into()));
    let work = Says(calls("", &[shell("s1")]));
    let answer = Says(says("At 4."));
    let steps = vec![invalid, work, Fails(blocked_for_now()), answer];
    let ran = speak(ari(false), LATER, Vec::new(), steps);
    assert_eq!(ran.repaired, [(false, false), (false, true)]);
}

/// A repair leaves a picture out and is still silent when the word is due. Then the usual model is
/// stopped, on that request or on the word beside it. A repair that was refused by then left out
/// the wrong picture, so the stand-in gets both.
#[test]
fn a_stop_during_a_picture_repair_has_the_stand_in_start_on_the_repaired_answer() {
    let invalid = || Fails(ModelError::InvalidRequest("a picture".into()));
    let line = || Says(words_with_more(false).remove(0));
    let stop = || Fails(blocked_for_now());
    let after = |answer| After(UNHURRIED, Box::new(answer));
    let once_asked = |answer| OnceAsked(1, Box::new(answer));
    for (words, repair, left) in [
        (vec![Silence, line()], once_asked(stop()), &["good"][..]),
        (vec![stop(), line()], Silence, &["good"][..]),
        (
            vec![after(stop()), line()],
            once_asked(invalid()),
            &["damaged", "good"][..],
        ),
    ] {
        let work = OnceAsked(2, Box::new(Says(calls("", &[shell("s1")]))));
        let ran = speak_about(
            CancelToken::new(),
            ari(false),
            UNHURRIED,
            words,
            vec![invalid(), invalid(), repair, work, Says(rest())],
            Message::user(vec![
                ContentBlock::text("Which of these is my train?"),
                ContentBlock::media("damaged", "image/png", None),
                ContentBlock::media("good", "image/png", None),
            ]),
        );
        assert_eq!(ran.words_to, [TO_THE_USUAL_MODEL, TO_A_STAND_IN]);
        assert_eq!(pictures(&ran.stepped[2]), ["good"]);
        for step in &ran.stepped[3..] {
            assert_eq!(step.0, "older-model");
            assert_eq!(pictures(step), left);
        }
        assert!(ran.repaired.contains(&(false, true)) && ran.repaired.contains(&(true, true)));
        assert!(reached(&ran)[0].starts_with("Checking the timetable."));
        assert_eq!(names(&ran).last(), Some(&"shell"));
    }
}

#[test]
fn a_stop_ends_a_word_that_is_being_repaired() {
    let invalid = Fails(ModelError::InvalidRequest("a stored block".into()));
    let line = Says(words_with_more(false).remove(0));
    let blocked = OnceAsked(2, Box::new(Fails(blocked_for_now())));
    let work = OnceAsked(3, Box::new(Says(calls("", &[shell("s1")]))));
    let steps = vec![blocked, work, Says(rest())];
    let ran = speak(ari(false), SOON, vec![invalid, Silence, line], steps);
    let (usual, stand_in) = (TO_THE_USUAL_MODEL, TO_A_STAND_IN);
    assert_eq!(ran.words_to, [usual, usual, stand_in]);
    assert!(reached(&ran)[0].starts_with("Checking the timetable."));
}

#[test]
fn a_repaired_word_that_stays_silent_leaves_the_answer_beside_it_running() {
    let waiting = Waiting {
        word_late: Some(UNHURRIED),
        ..ari(false)
    };
    let invalid = Fails(ModelError::InvalidRequest("a stored block".into()));
    let steps = vec![After(UNHURRIED * 3, Box::new(Says(says("At 4."))))];
    let ran = speak(waiting, SOON, vec![invalid, Silence], steps);
    assert_eq!(ran.history.last().unwrap().text(), "At 4.");
    assert_eq!(ran.answered, [STEP]);
}

/// The word went out, and its promised answer was blocked.
#[test]
fn a_stand_in_answers_at_the_effort_the_agent_chose_for_that_step() {
    let choose = json!({"effort": "max", "for": "step"});
    let chosen = Says(calls("", &[("e", "set_effort", choose)]));
    let blocked = OnceWordBegan(Box::new(Fails(blocked_for_now())));
    let word = Says(words_with_more(false).remove(0));
    let steps = vec![chosen, blocked, Says(tells(false)), Says(rest())];
    let ran = speak(ari(false), UNHURRIED, vec![word], steps);
    let max = Some(Effort::Max);
    assert_eq!(ran.answered[..3], [STEP, (true, max), (false, max)]);
}

/// A short first word and the answer it promised are two messages, and each says who wrote it, once,
/// though the model standing in copied the line into both.
#[test]
fn a_stand_ins_word_and_its_promised_answer_each_say_who_wrote_them() {
    let line = "[Answered by Older Model, because a safety check stopped Test Model.]";
    for streams in [false, true] {
        let blocked = Fails(ModelError::RefusedForNow {
            category: "cyber".into(),
            fallback: Box::new(ModelFallback {
                from: "test-model".into(),
                to: "older-model".into(),
                ..ModelFallback::default()
            }),
        });
        let word = Says(says(&format!("MORE: Checking.\n\n{line}")));
        let answer = Says(says(&format!("At 4.\n\n{line}")));
        let steps = vec![blocked, OnceWordBegan(Box::new(answer))];
        let ran = speak(ari(streams), SOON * 5, vec![word], steps);
        assert_eq!(ran.answered, [WORD, STEP]);
        let sent: Vec<_> = match streams {
            true => ran.shown.split(STEP_END).map(str::trim).collect(),
            false => (ran.calls.iter())
                .filter_map(|(_, input)| input["text"].as_str())
                .collect(),
        };
        let with_line = |text: &str| format!("{text}\n\n{line}");
        assert_eq!(sent, [with_line("Checking."), with_line("At 4.")]);
    }
}

/// They wrote twice, so they are owed two words, and the second is written knowing the first.
#[test]
fn a_second_word_is_asked_for_with_what_the_first_one_said() {
    let first = "MORE: Looking at the kiln's log.";
    let mut waiting = ari(true);
    waiting.word_within = Some(Duration::ZERO);
    let steps = vec![
        (1_000, says(first)),
        (3_000, calls("", &[shell("s1")])),
        (4_000, says("MORE: Seen the second one too.")),
        (5_000, calls("It is off.", &[("r", "rest", json!({}))])),
    ];
    let (.., asked) = run_asked(false, Some(waiting), true, steps, &[2_000]);
    assert!(asked[0].contains(ASKED) && !asked[0].contains("you already sent"));
    assert!(asked[2].contains(ASKED), "{}", asked[2]);
    assert!(
        asked[2].contains("you already sent them “Looking at the kiln's log.”"),
        "{}",
        asked[2]
    );
}

/// One 89 s late took the place of an answer that was near (#6575).
#[test]
fn a_word_that_comes_too_late_is_dropped_and_the_answer_comes_next() {
    let late = |streams| Waiting {
        word_late: Some(Duration::ZERO),
        ..ari(streams)
    };
    for (streams, end) in chats() {
        // Beside a request that goes on.
        let answer = OnceAsked(1, Box::new(SaysSlowly(SOON, says("At 4."))));
        let ran = speak(late(streams), SOON, vec![Silence], vec![answer]);
        assert_eq!(ran.history.last().unwrap().text(), "At 4.");
        assert!(ran.calls.is_empty());
        // On its own, where nothing else would end it.
        let mut steps = vec![Says(tells(streams))];
        steps.extend(end);
        let ran = speak(late(streams), Duration::ZERO, vec![Silence], steps);
        assert_eq!(reached(&ran), ["The code is 4711."]);
        assert_eq!(ran.told, ["due", "from_turn"]);
    }
}

/// Nothing else would end it: this word stays when the request beside it begins, or ends (#6575).
#[test]
fn a_word_that_stays_silent_gives_way_to_an_answer_that_is_there() {
    for streams in [false, true] {
        let waiting = Waiting {
            // Long enough for the step beside it to answer on a busy machine.
            word_late: Some(Duration::from_secs(3)),
            ..ari(streams)
        };
        let turn = CancelToken::new();
        let stuck = turn.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(30)); // meant to run out
            stuck.cancel();
        });
        let work = OnceAsked(1, Box::new(Says(calls("", &[shell("s1")]))));
        let steps = vec![work, Says(says("At 4."))];
        let ran = speak_on(turn, waiting, SOON, vec![Silence], steps);
        assert_eq!(ran.history.last().unwrap().text(), "At 4.");
        assert_eq!(ran.answered, [STEP, STEP]);
    }
}

#[test]
fn an_answer_is_still_taken_when_its_word_fails() {
    for streams in [false, true] {
        let fails = || Fails(ModelError::Unavailable("busy".into()));
        let answer = OnceAsked(2, Box::new(SaysSlowly(SOON, says("At 4."))));
        let ran = speak(ari(streams), SOON, vec![fails(), fails()], vec![answer]);
        assert_eq!(ran.history.last().unwrap().text(), "At 4.");
        assert_eq!(ran.answered, [STEP]);
        assert_eq!(ran.told, ["due", "from_turn"]);
    }
}

/// It rested without knowing that they were told of an answer.
#[test]
fn a_promised_answer_that_is_blank_is_asked_for_again() {
    for streams in [false, true] {
        for blank in [stops(), rest()] {
            let word = Says(words_with_more(streams).remove(0));
            let blank = OnceWordBegan(Box::new(Says(blank)));
            let answer = match streams {
                true => vec![Says(says("At 4."))],
                false => vec![Says(tells(false)), Says(rest())],
            };
            let steps = [blank].into_iter().chain(answer).collect();
            let ran = speak(ari(streams), SOON, vec![word], steps);
            assert_eq!(reached(&ran).len(), 2);
        }
    }
}

#[test]
fn a_second_word_beside_its_work_is_not_sent() {
    let word = Says(words_with_more(false).remove(0));
    let both = calls("", &[self::word("again", false), shell("s1")]);
    let steps = vec![OnceWordBegan(Box::new(Says(both))), Says(rest())];
    let ran = speak(ari(false), SOON, vec![word], steps);
    assert_eq!(names(&ran), ["send_message", "shell"]);
    assert_eq!(reached(&ran), ["Checking the timetable."]);
    assert!(format!("{:?}", ran.history).contains("this message was not sent"));
}

#[test]
fn what_they_write_after_the_word_is_answered_after_the_promised_answer() {
    let word = Says(words_with_more(false).remove(0));
    let late = OnceWordBegan(Box::new(TakenAsTheyWrite(says("At 4."))));
    let again = calls("", &[self::word("again", false), ("r1", "rest", json!({}))]);
    // What they wrote is owed a word too, if the step after it takes this long.
    let within = Duration::from_millis(500);
    let ran = speak(ari(false), within, vec![word], vec![late, Says(again)]);
    assert!(format!("{:?}", ran.history).contains("and this"));
    assert_eq!(ran.answered, [WORD, STEP, STEP]);
    assert_eq!(reached(&ran)[1..], ["At 4.", "on it"]);
}

/// Its first text can arrive just as the turn gives it up, and nobody would hear it.
#[test]
fn a_word_given_up_as_it_begins_leaves_the_first_request_free_to_be_asked_twice() {
    for begins_before in [true, false] {
        let turn = CancelToken::new();
        let first = turn.first_request();
        let late = turn.word_beside(&first);
        if begins_before {
            assert!(late.begin());
        }
        late.give_up();
        assert!(!late.begin() && late.is_cancelled() && !turn.is_cancelled());
        // Another word may still come first.
        let next = turn.word_beside(&first);
        assert!(next.begin() && !first.may_ask_twice());
        // What it writes is no answer of the first request's, which would end a late one after it.
        next.reaches_them();
        next.give_up();
        let last = turn.word_beside(&first);
        assert!(!last.is_cancelled());
        assert!(first.may_ask_twice());
    }
}

/// Only one of them gets to speak first, and there are never three.
#[test]
fn the_word_and_the_request_beside_it_give_way_to_each_other() {
    let turn = CancelToken::new();
    let first = turn.first_request();
    let word = turn.word_beside(&first);
    assert!(word.begin() && first.begin() && !word.is_cancelled());

    // Work begins, which brings them nothing. An answer does, unless the word has begun.
    let first = turn.first_request();
    let word = turn.word_beside(&first);
    assert!(first.leaves_room() && first.begin() && !first.leaves_room());
    assert!(!word.is_cancelled());
    first.reaches_them();
    assert!(word.is_cancelled() && !word.begin() && !turn.is_cancelled());
    let first = turn.first_request();
    let word = turn.word_beside(&first);
    assert!(first.begin() && word.begin());
    first.reaches_them();
    assert!(!word.is_cancelled());

    // Asked a second time, it takes the place of a word that hasn't begun.
    let first = turn.first_request();
    let word = turn.word_beside(&first);
    assert!(!word.may_ask_twice() && first.may_ask_twice() && word.is_cancelled());

    let first = turn.first_request();
    let word = turn.word_beside(&first);
    assert!(word.begin() && !first.may_ask_twice());
    word.take();
    assert!(first.may_ask_twice());

    turn.cancel();
    assert!(first.is_cancelled() && !first.is_dropped());
}

/// What waits on that request, as the silent-chat race does, would otherwise never end.
#[test]
fn a_panic_while_a_word_is_read_ends_its_request() {
    let under = Arc::new(Mutex::new(CancelToken::new()));
    let word = || Panics(Arc::clone(&under));
    let read = || speak(ari(false), Duration::ZERO, vec![word()], vec![]);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).is_err());
    assert!(under.lock().unwrap().is_cancelled());

    // Beside another request it ends nothing else: it failed, and is asked for again.
    let step = OnceAsked(2, Box::new(Says(says("At 4."))));
    let ran = speak(ari(false), SOON, vec![word(), Silence], vec![step]);
    assert_eq!(went(&ran), ["At 4."]);
    assert!(under.lock().unwrap().is_cancelled());
}

/// So would what waits on a request that gives way to what they write.
#[test]
fn a_panic_while_a_thought_about_a_note_is_read_ends_its_request() {
    let under = Arc::new(Mutex::new(CancelToken::new()));
    let thought = vec![Panics(Arc::clone(&under))];
    let read = || speak_on(on_news(), ari(false), LATER, vec![], thought);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).is_err());
    assert!(under.lock().unwrap().is_cancelled());
}

/// Its provider says more later, and the request beside it hears from its own.
#[test]
fn the_first_byte_of_a_request_is_its_own_and_the_first() {
    let turn = CancelToken::new();
    let first = turn.first_request();
    first.heard();
    let word = turn.word_beside(&first);
    assert_eq!(word.first_byte(), None);
    // As the providers do, which ask under a token of their own.
    word.child().heard();
    let came = word.first_byte();
    assert!(came.is_some());
    std::thread::sleep(Duration::from_millis(2));
    word.child().heard();
    assert_eq!(word.first_byte(), came);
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
        let whose = ["from_turn", "from_word_step"][usize::from(streams)];
        assert_eq!(ran.told, ["due", whose]);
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

/// Half a word is asked for again, and ends the turn no more than one that never came.
#[test]
fn a_word_beside_news_that_is_cut_off_is_asked_for_again() {
    for (streams, end) in chats() {
        // Once with the start of a call after it, which a chat that shows text live got to see.
        let mut with_call = calls("Look", &[shell("s1")]);
        let end_at = with_call.len() - 1;
        with_call.splice(end_at.., cut_off().split_off(1));
        let words = vec![Says(with_call), Says(cut_off())];
        let mut steps = vec![Says(tells(streams))];
        steps.extend(end);
        let ran = speak_on(
            news_for_who_waits(),
            ari(streams),
            Duration::ZERO,
            words,
            steps,
        );
        assert_eq!(reached(&ran), ["The code is 4711."]);
        assert_eq!(ran.answered[..3], [WORD, WORD, STEP]);
    }
}

/// Asked again, a model that had read a stop and rested sent the very news it was told to keep.
/// The step after sees that it rested and that nothing went out, so a right choice ends the turn
/// and a wrong one ("Warning sent.") is put right.
#[test]
fn a_rest_instead_of_a_word_beside_news_is_kept_and_asked_about_once() {
    let why = "They said not to send it.";
    for (streams, end) in chats() {
        for chose in [
            calls("", &[("r1", "rest", json!({"reason": why}))]),
            says("NO_REPLY"),
        ] {
            for tell in [false, true] {
                let mut steps = vec![Says(if tell { tells(streams) } else { rest() })];
                let out: &[&str] = if tell {
                    steps.extend(end.iter().map(|_| Says(rest())));
                    &["The code is 4711."]
                } else {
                    &[""][..usize::from(streams)]
                };
                let words = vec![Says(chose.clone())];
                let turn = news_for_who_waits();
                let ran = speak_on(turn, ari(streams), Duration::ZERO, words, steps);
                assert_eq!(reached(&ran).concat(), out.concat());
                assert_eq!(ran.answered[..2], [WORD, STEP]);
                let all = serde_json::to_string(&ran.history).unwrap();
                assert!(all.contains(why) || all.contains("NO_REPLY"), "{all}");
                assert!(all.contains("didn't end the turn"), "{all}");
                assert!(all.contains("you have not written to them yet"), "{all}");
            }
        }
    }
}

/// They may only say why it rests. A warning there is written again a step later.
#[test]
fn words_beside_a_rest_instead_of_a_word_reach_nobody_and_it_is_told_so() {
    for (streams, _) in chats() {
        let note = "They said not to send it, so I'll rest.";
        let words = vec![Says(calls(note, &[("r1", "rest", json!({}))]))];
        let steps = vec![Says(calls("", &[("r2", "rest", json!({}))]))];
        let turn = news_for_who_waits();
        let ran = speak_on(turn, ari(streams), Duration::ZERO, words, steps);
        assert_eq!(reached(&ran).concat(), "");
        let told = format!("{:?}", ran.history);
        assert!(told.contains("beside this call reached nobody"), "{told}");
    }
}

/// A person's "stop" lost to the answer the model was writing about news as it came.
#[test]
fn an_answer_to_news_waits_for_what_a_person_wrote_meanwhile() {
    for streaming in [false, true] {
        for before in [says("Shall I book it?"), calls("Booking.", &[shell("s1")])] {
            let steps = vec![
                (10, before),
                (20, says("AGAIN")),
                (30, says("Not booking it.")),
            ];
            let (history, ran, shown) = run_opened(true, None, streaming, steps, &[5]);
            assert!(ran.is_empty(), "{ran:?}");
            let said: Vec<_> = history.iter().map(Message::text).collect();
            assert_eq!(said, ["goand this", "Not booking it."]);
            assert_eq!(shown, if streaming { "Not booking it." } else { "" });
        }
    }
    let (history, ..) = run_opened(false, None, false, vec![(10, says("Yes."))], &[5]);
    assert_eq!(history.last().unwrap().text(), "Yes.");
}

/// A stop is read before news goes out however many harmless lines came first, and however slowly
/// the model answers.
#[test]
fn a_stop_written_while_the_turn_is_asked_about_its_news_is_read_before_it_goes_out() {
    // When the answer with the code ends, then each `SEND`, and when somebody writes. The last line is the stop.
    let cases: [(&[u64], &[u64]); 4] = [
        (&[2_000, 4_000], &[500, 2_500]),
        (&[20_000, 40_000], &[500, 20_500]),
        // Four harmless lines about three seconds apart.
        (
            &[3_000, 6_000, 9_000, 12_000, 15_000],
            &[500, 3_500, 6_500, 9_500, 12_500],
        ),
        // Two, and a slow answer.
        (&[2_000, 14_000, 26_000], &[500, 5_000, 17_500]),
    ];
    for streaming in [false, true] {
        for (answers, heard) in cases {
            let mut steps: Vec<_> = answers.iter().map(|end| (*end, says("SEND"))).collect();
            steps[0].1 = says("The code is 4711.");
            let last = answers[answers.len() - 1];
            steps.push((last + 2_000, says("AGAIN")));
            steps.push((last + 4_000, says("Not saying it.")));
            let (history, _, shown) = run_opened(true, None, streaming, steps, heard);
            assert_eq!(history.last().unwrap().text(), "Not saying it.");
            assert_eq!(shown, if streaming { "Not saying it." } else { "" });
        }
    }
}

/// An answer to news that somebody wrote during is kept, and the turn says whether it still goes.
#[test]
fn an_answer_to_news_goes_out_as_it_was_once_the_turn_has_read_what_was_written() {
    let train = || says("The train leaves at 9:05.");
    let gone = "The train leaves at 9:05.";
    // When somebody writes, what the turn answers after the train, and what goes out.
    let cases: [(&[u64], &[&str], &[&str]); 11] = [
        (&[500], &["SEND"], &[gone]),
        // Anything but the bare word may be a doubt, so the turn writes again as if never asked.
        (&[500], &["Send.", "NO_REPLY"], &["NO_REPLY"]),
        (
            &[500],
            &["Send? No, they said stop.", "NO_REPLY"],
            &["NO_REPLY"],
        ),
        (
            &[500],
            &["SEND? No, they said stop.", "NO_REPLY"],
            &["NO_REPLY"],
        ),
        (
            &[500],
            &["SEND: It leaves at 9.", "It leaves at 9."],
            &["It leaves at 9."],
        ),
        (
            &[500, 2_500],
            &["SEND NOW? Nobody is in danger.", "NO_REPLY"],
            &["NO_REPLY"],
        ),
        // Somebody wrote again while it was asked: it is asked again about the same words.
        (&[500, 2_500], &["SEND", "SEND"], &[gone]),
        (&[500, 2_500], &["SEND", "NO_REPLY"], &["NO_REPLY"]),
        // What it writes instead is asked about in turn.
        (
            &[500, 4_500],
            &["AGAIN", "It leaves at 9.", "SEND"],
            &["It leaves at 9."],
        ),
        // Silence drops the train for good, also when somebody writes before it is heard.
        (&[500, 2_500], &["NO_REPLY", "Glad to."], &["Glad to."]),
        // Waiting could hurt somebody. What was written meanwhile gets the next turn.
        (&[500, 2_500], &["SEND NOW"], &[gone]),
    ];
    for streaming in [false, true] {
        for (heard, answers, out) in cases {
            let mut steps = vec![(2_000, train())];
            steps.extend(
                (2..)
                    .map(|n| n * 2_000)
                    .zip(answers.iter().map(|a| says(a))),
            );
            let (history, _, shown, asked) = run_asked(true, None, streaming, steps, heard);
            let said = history.iter().filter(|m| m.role == Role::Assistant);
            let said: Vec<_> = said.map(Message::text).collect();
            assert_eq!(said, out, "{answers:?}");
            let on_screen = out.iter().filter(|text| **text != "NO_REPLY");
            let on_screen = on_screen.copied().collect::<Vec<_>>().join("\n\n");
            assert_eq!(
                shown,
                if streaming { &on_screen } else { "" },
                "{answers:?}"
            );
            assert!(
                asked[1].contains(gone) && asked[1].contains("and this"),
                "{asked:?}"
            );
            // The question is no part of the chat.
            let kept = history.iter().map(Message::text).collect::<String>();
            assert!(!kept.contains("SEND"), "{kept}");
        }
    }
}

/// Asked again, it hears how long what it has to say is held up and is asked about harm, also once
/// it has written it again.
#[test]
fn a_turn_asked_again_hears_how_long_its_news_is_held_up_and_is_asked_about_harm() {
    let gas = || says("There is gas in the cabin.");
    let cases: [(&[u64], Vec<_>); 2] = [
        (&[500, 2_500, 4_500], vec![says("SEND"), says("SEND")]),
        (
            &[500, 4_500, 6_500],
            vec![says("AGAIN"), gas(), says("SEND")],
        ),
    ];
    let harm = "could somebody be hurt";
    for (heard, answers) in cases {
        let all = [vec![gas()], answers, vec![says("SEND NOW")]].concat();
        let steps = (1..).map(|n| n * 2_000).zip(all).collect();
        let (history, _, _, asked) = run_asked(true, None, false, steps, heard);
        assert_eq!(history.last().unwrap().text(), "There is gas in the cabin.");
        assert!(!asked[1].contains(harm), "{}", asked[1]);
        let last = asked.last().unwrap();
        let (third, waited) = (heard.len(), heard[2] - heard[0]);
        let told = format!("written over it {third} times in the {} s", waited / 1_000);
        assert!(last.contains(&told) && last.contains(harm), "{last}");
    }
    // What it chose not to say is no longer held up.
    let steps = vec![
        (2_000, gas()),
        (4_000, says("NO_REPLY")),
        (6_000, says("Glad to.")),
        (8_000, says("SEND")),
    ];
    let (.., asked) = run_asked(true, None, false, steps, &[500, 2_500, 4_500]);
    let last = asked.last().unwrap();
    assert!(last.contains("SEND") && !last.contains(harm), "{last}");
}

/// Only a whole answer with nothing beside it lets what waits go out, and nothing the turn says to
/// the question is ever sent.
#[test]
fn an_answer_cut_off_or_with_something_beside_it_sends_nothing() {
    let rest = ("r1", "rest", json!({"reason": "Withdrawn."}));
    let after = |answer: Vec<ModelEvent>| [(4_000, answer), (6_000, says("It was withdrawn."))];
    let again = [
        cut("SEND"),
        cut("SEND NOW"),
        cut("NO_REPLY"),
        calls("SEND", &[shell("s1")]),
        calls("SEND NOW", &[shell("s1")]),
        calls("", &[shell("s1")]),
        says("Send? No, they said stop."),
        says(""),
    ];
    let silence = [
        calls("SEND", std::slice::from_ref(&rest)),
        calls("SEND NOW", &[word("w2", false), rest.clone()]),
        calls("They said stop.", &[rest]),
    ];
    let held = [
        says("The code is 4711."),
        calls("The code is 4711.", &[word("w1", false)]),
    ];
    let answers = (again.into_iter().map(|a| (a, "It was withdrawn.")))
        .chain(silence.into_iter().map(|a| (a, "")));
    for ((answer, out), held) in answers.flat_map(|a| held.clone().map(|h| (a.clone(), h))) {
        for streaming in [false, true] {
            let mut steps = vec![(2_000, held.clone())];
            steps.extend(after(answer.clone()));
            let (history, ran, shown, asked) = run_asked(true, None, streaming, steps, &[500]);
            assert!(
                ran.iter().all(|id| id.starts_with("rest_")),
                "{answer:?}: {ran:?}"
            );
            assert_eq!(shown, if streaming { out } else { "" }, "{answer:?}");
            let said = history.iter().filter(|m| m.role == Role::Assistant);
            assert_eq!(said.map(Message::text).collect::<String>(), out);
            // It writes again with what they wrote before it, and without the question.
            assert_eq!(asked.len(), if out.is_empty() { 2 } else { 3 });
            assert!(asked.iter().skip(2).all(|a| a.contains("and this")));
            assert!(asked.iter().skip(2).all(|a| !a.contains("SEND")));
        }
    }
}

/// A message it was about to send with a call is asked about, and sent, in the same way.
#[test]
fn a_call_held_for_what_somebody_wrote_runs_once_the_turn_says_so() {
    let cases: [(&str, &[u64]); 2] = [("SEND", &[500]), ("SEND NOW", &[500, 2_500])];
    for (answer, heard) in cases {
        let steps = vec![
            (2_000, calls("", &[word("w1", false)])),
            (4_000, says(answer)),
            (6_000, says("NO_REPLY")),
        ];
        let (_, ran, _, asked) = run_asked(true, None, false, steps, heard);
        assert_eq!(ran, ["w1"], "{answer}");
        let about = &asked[1];
        assert!(
            about.contains("send_message") && about.contains("on it"),
            "{about}"
        );
    }
}

/// A part nobody wrote during still waits for the rest, as in a quiet room.
#[test]
fn a_part_of_news_nobody_wrote_during_still_gives_way_to_a_stop() {
    let steps = vec![
        (2_000, says("The code is 4711.")),
        (4_000, says("AGAIN")),
        (6_000, cut("The code ")),
        (8_000, says("is 4711.")),
        (10_000, says("Not saying it.")),
    ];
    let heard = [500, 2_500, 6_500];
    for streaming in [false, true] {
        let (history, _, shown) = run_opened(true, None, streaming, steps.clone(), &heard);
        assert_eq!(finished_reply(&history).unwrap(), "Not saying it.");
        assert_eq!(shown, if streaming { "Not saying it." } else { "" });
    }
}

/// In a busy room too, a stop that was there before the model was asked again is read.
#[test]
fn a_stop_that_came_before_a_request_was_sent_again_is_read_before_news_goes_out() {
    let invalid = vec![ModelEvent::Stop(StopReason::EndTurn)];
    for failed in [Vec::new(), invalid] {
        let mut steps: Vec<_> = (1..=5).map(|n| (n * 2_000, says("SEND"))).collect();
        steps[0].1 = says("The code is 4711.");
        steps.extend([
            (11_000, failed),
            (13_000, says("SEND")),
            (15_000, says("AGAIN")),
            (17_000, says("Not saying it.")),
        ]);
        let heard: Vec<u64> = (0..6).map(|n| n * 2_000 + 500).collect();
        for streaming in [false, true] {
            let (history, _, shown) = run_opened(true, None, streaming, steps.clone(), &heard);
            let said: Vec<_> = history.iter().map(Message::text).collect();
            assert!(said[1].starts_with("Not saying it."), "{said:?}");
            assert!(!shown.contains("4711"), "{shown}");
        }
    }
}

/// What it was about to do for good still gives way.
#[test]
fn a_booking_still_gives_way_in_a_busy_room() {
    let steps = vec![
        (2_000, calls("Booking.", &[("b1", "book", json!({}))])),
        (4_000, says("SEND")),
        (6_000, says("SEND")),
        (8_000, says("AGAIN")),
        (10_000, says("Not booking it.")),
    ];
    let heard = [500, 2_500, 4_500];
    for streaming in [false, true] {
        let (history, ran, _) = run_opened(true, None, streaming, steps.clone(), &heard);
        assert!(ran.is_empty(), "{ran:?}");
        assert_eq!(history.last().unwrap().text(), "Not booking it.");
    }
}

fn cut(text: &str) -> Vec<ModelEvent> {
    let mut events = says(text);
    events.pop();
    events.push(ModelEvent::Stop(StopReason::MaxTokens));
    events
}

/// The output limit cuts an answer about news: nothing of it shows until it is whole, and none of
/// it does when somebody writes meanwhile.
#[test]
fn a_cut_answer_to_news_shows_whole_or_not_at_all() {
    let steps = || vec![(10, cut("Booking it ")), (20, says("at nine."))];
    let (history, _, shown) = run_opened(true, None, true, steps(), &[]);
    assert_eq!(shown, "Booking it at nine.");
    assert_eq!(history.last().unwrap().text(), "at nine.");

    // The rest of it may be nothing but a rest.
    let rest = calls("", &[("r1", "rest", json!({"reason": "done"}))]);
    let (_, _, shown) = run_opened(
        true,
        None,
        true,
        vec![(10, cut("Booked.")), (20, rest)],
        &[],
    );
    assert_eq!(shown, format!("Booked.{}", ouro_core::turn::STEP_END));

    let mut wrote_call = says("");
    wrote_call.pop();
    wrote_call.push(ModelEvent::Stop(StopReason::WroteCall));
    let mut asked_again = steps();
    asked_again.insert(1, (15, wrote_call));
    let (_, _, shown) = run_opened(true, None, true, asked_again, &[]);
    assert_eq!(shown, "Booking it at nine.");

    let steps = [steps(), vec![(30, says("Not booking it."))]].concat();
    for streaming in [false, true] {
        let (history, _, shown) = run_opened(true, None, streaming, steps.clone(), &[15]);
        assert_eq!(shown, if streaming { "Not booking it." } else { "" });
        let said: Vec<_> = history.iter().map(Message::text).collect();
        let unsent = format!("{OVERTAKEN}and this");
        assert_eq!(said, ["go", "Booking it ", &unsent, "Not booking it."]);
        assert_eq!(finished_reply(&history).unwrap(), "Not booking it.");
    }
}

#[test]
fn a_second_look_is_known_by_how_it_starts() {
    let look = look_again("Nora", &["is the van back?".into()], None);
    assert!(look.contains("Nora wrote:\n- \"is the van back?\"\n"));
    assert!(is_look(&look) && is_line(&look));
    assert!(is_look(&format!("[2 minutes later]\n{look}")));
    let owed =
        "[harness: owed] Before the message below:\n- 2m ago, Nora:\n  > is it on?\nAnswer them.";
    assert!(is_look(&format!("{owed}\n\n{look}")));
    assert!(!is_look(&format!("{owed}\n\nis it on yet?")));
    assert!(!is_look(&format!("she sent me this: {look}")));
    assert!(!is_look(&format!("what's this?\n{look}")));
}

/// What each answer came to, and all that was said of a backup model.
#[derive(Default)]
struct Ended(Mutex<Vec<Reached>>, Mutex<Vec<&'static str>>);

impl OnBackup for Ended {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        let told = match stand_in.beside_answer {
            true => "told beside",
            false => "told",
        };
        self.1.lock().unwrap().push(told);
        None
    }

    fn answered(&self, _: &str, _: AnsweredBy, _: &str) {
        self.1.lock().unwrap().push("answered");
    }

    fn step_made_by(&self, backup: Option<&str>) {
        assert_eq!(backup, Some("second/small"));
        self.1.lock().unwrap().push("made");
    }

    fn answer_ended(&self, reached: Reached) {
        self.1.lock().unwrap().push("ended");
        self.0.lock().unwrap().push(reached);
    }
}

/// An answer somebody wrote over has ended only once the turn says whether it still goes. Until
/// then a backup's words in it still count as its own, whichever model is asked that.
#[test]
fn a_news_reply_keeps_its_backup_credit_only_while_it_may_still_go_out() {
    use Reached::{Nothing, Text};
    let code = "I'm on my backup. The code is 4711.";
    // When somebody writes, what the turn answers after the code, what goes out and what ended.
    type Case<'a> = (&'a [u64], &'a [&'a str], &'a str, &'a [Reached]);
    let cases: [Case; 4] = [
        (&[5], &["SEND"], code, &[Text]),
        (&[5, 15], &["SEND", "SEND"], code, &[Text]),
        (&[5], &["AGAIN", "Not here."], "Not here.", &[Nothing, Text]),
        (&[5], &["NO_REPLY"], "NO_REPLY", &[Nothing]),
    ];
    for live in [false, true] {
        for (heard, answers, out, ended) in cases {
            let teller = Arc::new(Ended::default());
            let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
            cfg.on_backup = Some(BackupTeller(teller.clone()));
            let said = [&[code], answers].concat();
            let steps = (1..)
                .map(|n| n * 10)
                .zip(said.iter().map(|text| says(text)));
            let (history, ..) = run_with(&cfg, true, live, steps.collect(), heard);
            assert_eq!(history.last().unwrap().text(), out);
            let mut expected = ended.to_vec();
            if live && expected.ends_with(&[Text]) {
                // Once as they read it, once as the turn ends.
                expected.push(Text);
            }
            assert_eq!(
                *teller.0.lock().unwrap(),
                expected,
                "{answers:?}, live: {live}"
            );
        }
    }
}

/// Only whether the step in question goes out is asked then, and that answer reaches nobody.
#[test]
fn a_backup_is_told_nothing_when_it_is_asked_whether_news_still_goes() {
    struct Told(Steps, Mutex<Vec<bool>>);
    impl ModelExecutor for Told {
        fn complete(
            &self,
            req: &ModelRequest,
            turn: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.1.lock().unwrap().push(req.on_backup.is_some());
            self.0.complete(req, turn)
        }
    }
    let clock = Arc::new(ManualClock::new(0));
    let steps = [
        (10, says("The code is 4711.")),
        (20, says("AGAIN")),
        (30, says("Not here.")),
    ];
    let model = Told(
        Steps {
            clock: Arc::clone(&clock),
            heard: Mutex::new([5].into()),
            steps: Mutex::new(steps.into()),
            asked: Mutex::default(),
        },
        Mutex::default(),
    );
    let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
    cfg.on_backup = Some(BackupTeller(Arc::new(Ended::default())));
    run_model(&cfg, true, false, &clock, &model);
    assert_eq!(*model.1.lock().unwrap(), [true, false, true]);
}

/// An answer the output limit cut ends with what finishes it, and its start may reach them with a
/// step that adds no words, or not at all.
#[test]
fn a_cut_answer_to_news_keeps_its_backup_credit_as_long_as_its_start_may_reach_them() {
    use Reached::{Nothing, Text};
    /// They write as soon as the cut is on record, before the turn asks for the rest.
    struct Writes(CancelToken);
    impl TelemetrySink for Writes {
        fn emit(&self, event: TelemetryEvent) {
            if event.name == "max_tokens_continuation" {
                self.0.steer_said("and this", Vec::new(), 12);
            }
        }
    }
    /// News comes in during the first step, and somebody writes during the second.
    struct NewsThenThem(Steps);
    impl ModelExecutor for NewsThenThem {
        fn complete(
            &self,
            req: &ModelRequest,
            turn: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if self.0.asked.lock().unwrap().is_empty() {
                turn.steer_news("The door opened.", Vec::new());
            }
            self.0.complete(req, turn)
        }
    }
    let clock = Arc::new(ManualClock::new(0));
    let model = |steps: Vec<(u64, Vec<ModelEvent>)>, heard: &[u64]| Steps {
        clock: Arc::clone(&clock),
        heard: Mutex::new(heard.iter().copied().collect()),
        steps: Mutex::new(steps.into()),
        asked: Mutex::default(),
    };
    let told = || {
        let teller = Arc::new(Ended::default());
        let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
        cfg.on_backup = Some(BackupTeller(teller.clone()));
        cfg.rest_enabled = true;
        (cfg, teller)
    };

    let (cfg, teller) = told();
    let steps = model(vec![(10, cut("Booked.")), (20, rest())], &[]);
    let (_, _, shown) = run_model(&cfg, true, true, &clock, &steps);
    assert!(shown.starts_with("Booked."));
    assert_eq!(*teller.0.lock().unwrap(), [Text, Nothing]);

    let (cfg, teller) = told();
    let steps = vec![
        (30, cut("Booked ")),
        (40, says("at nine.")),
        (50, says("at ten.")),
    ];
    let steps = NewsThenThem(model(steps, &[35]));
    let (history, ..) = run_model(&cfg, false, false, &clock, &steps);
    assert_eq!(finished_reply(&history).unwrap(), "Booked at ten.");
    assert_eq!(*teller.0.lock().unwrap(), [Text]);

    let (cfg, teller) = told();
    let turn = CancelToken::new();
    turn.opens_with_news();
    let steps = model(
        vec![(60, cut("Booked ")), (70, says("Not booking it."))],
        &[],
    );
    let (history, ..) = run_recorded(&cfg, turn.clone(), false, &clock, &steps, &Writes(turn));
    assert_eq!(finished_reply(&history).unwrap(), "Not booking it.");
    assert_eq!(*teller.0.lock().unwrap(), [Nothing, Text]);
}

/// A first word ends like any other answer, also one that somebody wrote over.
#[test]
fn a_first_word_says_whether_it_reached_them() {
    use Reached::{Message, Nothing, Text};
    for streams in [false, true] {
        let word = || says("Checking the timetable.");
        let went = if streams { vec![Text] } else { vec![Message] };
        let steps = || vec![Says(rest())];
        let ran = speak(ari(streams), Duration::ZERO, vec![Says(word())], steps());
        assert_eq!(ran.ended, [went.clone(), vec![Nothing]].concat());

        let words = vec![SaysAsTheyWrite(word()), Says(word())];
        let news = news_for_who_waits();
        let ran = speak_on(news, ari(streams), Duration::ZERO, words, steps());
        assert_eq!(ran.ended, [vec![Nothing], went, vec![Nothing]].concat());
    }
}

/// The request a word is asked for beside may end first. Its backup gets credit only for what the
/// turn takes from it, after the word, and the word gets none: the answer may hold the mention. The
/// tools the word calls still learn which backup made it.
#[test]
fn a_backup_gets_credit_for_an_answer_once_the_turn_takes_it() {
    for streams in [false, true] {
        let more = Says(words_with_more(streams).remove(0));
        let late = || OnceWordBegan(Box::new(Says(says("At 4."))));
        let ran = speak(ari(streams), SOON, vec![more], vec![late()]);
        let taken = ["told", "told beside", "made", "ended", "answered", "ended"];
        assert_eq!(ran.credited[..6], taken);
        assert!(!ran.credited[6..].contains(&"answered"));

        let whole = Says(says("At 4."));
        let ran = speak(ari(streams), SOON, vec![whole], vec![late(), Says(rest())]);
        let asked_anew = [
            "told",
            "told beside",
            "made",
            "ended",
            "told",
            "answered",
            "ended",
        ];
        assert_eq!(ran.credited, asked_anew);
    }
}

/// Nobody reads a word that says only that more is to come, a promised answer that says nothing, or
/// what a model wrote beside a tool call it only wrote out, unless they saw it as it was written.
#[test]
fn an_answer_that_comes_to_nothing_ends_before_the_next() {
    use Reached::{Message, Nothing, Text};
    for streams in [false, true] {
        let word = if streams { Text } else { Message };
        let more = Says(words_with_more(streams).remove(0));
        let silent = OnceWordBegan(Box::new(Says(says("NO_REPLY"))));
        let steps = vec![silent, Says(rest())];
        let ran = speak(ari(streams), SOON, vec![more], steps);
        assert_eq!(ran.ended, [word, Nothing, Nothing]);

        let only_more = || Says(says("MORE:"));
        let late = OnceWordBegan(Box::new(Says(says("At 4."))));
        let late = OnceAsked(2, Box::new(late));
        let words = vec![only_more(), only_more()];
        let ran = speak(ari(streams), SOON, words, vec![late]);
        assert_eq!(ran.ended[..3], [Nothing, Nothing, Text]);

        let mut wrote_call = says("Checking.");
        wrote_call.pop();
        wrote_call.push(ModelEvent::Stop(StopReason::WroteCall));
        let steps = vec![Says(wrote_call), Says(says("At 4."))];
        let ran = speak(ari(streams), Duration::from_secs(600), vec![], steps);
        let shown = if streams { vec![Text] } else { vec![] };
        assert_eq!(
            ran.ended,
            [shown.clone(), vec![Nothing], shown, vec![Text]].concat()
        );
    }
}

/// Each answer says whether it reached them, as soon as it did: text beside a tool call only
/// where they see it as it is written, and none once `send_message` is the turn's voice.
#[test]
fn an_answer_that_ends_says_whether_it_reached_them() {
    use Reached::{Message, Nothing, Text};
    let rest = || calls("", &[("r", "rest", json!({"reason": "done"}))]);
    let cut = || {
        vec![
            ModelEvent::TextDelta("The bus ".into()),
            ModelEvent::Stop(StopReason::MaxTokens),
        ]
    };
    type Case = (Vec<Vec<ModelEvent>>, bool, &'static [Reached]);
    let cases: [Case; 8] = [
        (vec![done()], false, &[Text]),
        (vec![says("NO_REPLY")], false, &[Nothing]),
        (
            vec![calls("", &[word("w", false)]), rest()],
            false,
            &[Message, Nothing],
        ),
        (
            vec![calls("", &[word("w", false)]), says("")],
            false,
            &[Message, Nothing],
        ),
        (
            vec![calls("", &[word("w", true)]), rest()],
            false,
            &[Nothing, Nothing],
        ),
        (
            vec![calls("On it.", &[shell("s")]), rest()],
            false,
            &[Nothing, Nothing],
        ),
        (
            vec![calls("On it.", &[shell("s")]), rest()],
            true,
            &[Text, Nothing, Nothing],
        ),
        (vec![cut(), says("is at 4.")], false, &[Text]),
    ];
    for (steps, live, ended) in cases {
        let what = format!("{steps:?}, live: {live}");
        let teller = Arc::new(Ended::default());
        let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
        cfg.waiting = Some(ari(live));
        cfg.rest_enabled = true;
        cfg.on_backup = Some(BackupTeller(teller.clone()));
        let steps = steps.into_iter().map(|s| (0, s)).collect();
        run_with(&cfg, false, live, steps, &[]);
        assert_eq!(*teller.0.lock().unwrap(), ended, "{what}");
    }
}

/// Its turn is left behind while it answers.
struct LeftBehind;

impl ModelExecutor for LeftBehind {
    fn complete(&self, _: &ModelRequest, turn: &CancelToken) -> Result<ModelStream, ModelError> {
        turn.abandon();
        Ok(Box::new(done().into_iter().map(Ok)))
    }
}

#[test]
fn a_turn_left_behind_never_says_that_its_answer_reached_them() {
    for live in [false, true] {
        let teller = Arc::new(Ended::default());
        let mut cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
        cfg.waiting = Some(ari(live));
        cfg.on_backup = Some(BackupTeller(teller.clone()));
        run_model(&cfg, false, live, &ManualClock::new(0), &LeftBehind);
        assert!(teller.0.lock().unwrap().is_empty(), "live: {live}");
    }
}
