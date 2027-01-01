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
use ouro_core::waiting::{NOT_SENT, OVERTAKEN, SIZE, Wait, Waiting};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Each scripted step moves the clock to its time (ms since the turn started) before replying. One
/// with nothing in it is refused, for another model to answer, and one that only stops is a
/// request to repair.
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
        if events.is_empty() {
            return Err(ModelError::RefusedForNow {
                category: "cyber".into(),
                fallback: Box::new(ouro_core::ModelFallback {
                    from: "test-model".into(),
                    to: "other-model".into(),
                    answered: false,
                    tried: vec![ouro_core::TriedModel {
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

/// `send_message` (fails when its input says `fail`), `shell` and `book`; logs every call that ran.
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
    if news {
        cancel.opens_with_news();
    }
    let mut shown = String::new();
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
            &mut |words| shown.push_str(words),
        )
    } else {
        run_turn(&deps, &cfg, &mut history, Message::user_text("go"))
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

/// A person's "stop" lost to the answer the model was writing about news as it came.
#[test]
fn an_answer_to_news_waits_for_what_a_person_wrote_meanwhile() {
    for streaming in [false, true] {
        for before in [says("Shall I book it?"), calls("Booking.", &[shell("s1")])] {
            let steps = vec![(10, before), (20, says("Not booking it."))];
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
fn a_stop_written_while_an_answer_to_news_is_written_again_is_read_before_it_goes_out() {
    for streaming in [false, true] {
        for (each, lines) in [(2_000, 1), (2_000, 3), (20_000, 1)] {
            let mut steps: Vec<_> = (1..=lines + 1)
                .map(|n| (n * each, says("The code is 4711.")))
                .collect();
            steps.push(((lines + 2) * each, says("Not saying it.")));
            let heard: Vec<u64> = (0..=lines).map(|n| n * each + 500).collect();
            let (history, _, shown) = run_opened(true, None, streaming, steps, &heard);
            assert_eq!(history.last().unwrap().text(), "Not saying it.");
            assert_eq!(shown, if streaming { "Not saying it." } else { "" });
        }
    }
}

/// In a room where somebody writes during every answer, news was never said.
#[test]
fn news_is_said_in_a_room_where_people_never_pause() {
    for streaming in [false, true] {
        let steps = (1..=20)
            .map(|n| (n * 2_000, says(&format!("The bridge is closed ({n})."))))
            .collect();
        let heard: Vec<u64> = (1..=26).map(|n| n * 800).collect();
        let (history, _, shown) = run_opened(true, None, streaming, steps, &heard);
        let told = "The bridge is closed (6).";
        assert_eq!(history.last().unwrap().text(), told, "12 s after it came");
        assert_eq!(shown, if streaming { told } else { "" });
    }
}

/// News that is looked up first is said as soon.
#[test]
fn news_that_is_looked_up_is_said_in_a_room_where_people_never_pause() {
    for streaming in [false, true] {
        let mut steps: Vec<_> = (1..=5)
            .map(|n| (n * 2_000, says("It may be closed.")))
            .collect();
        steps.extend([
            (12_000, calls("", &[("r1", "look", json!({}))])),
            (14_000, says("It's closed.")),
            (16_000, says("Late.")),
        ]);
        let heard: Vec<u64> = (1..=26).map(|n| n * 800).collect();
        let (history, _, shown) = run_opened(true, None, streaming, steps, &heard);
        assert_eq!(history.last().unwrap().text(), "It's closed.");
        let shown = shown.replace(ouro_core::turn::STEP_END, "");
        assert_eq!(shown.trim(), if streaming { "It's closed." } else { "" });
    }
}

/// So is news too long for one reply, in parts as any answer is.
#[test]
fn news_too_long_for_one_reply_is_said_in_a_room_where_people_never_pause() {
    for streaming in [false, true] {
        let mut steps: Vec<_> = (1..=5).map(|n| (n * 2_000, cut("The bridge "))).collect();
        steps.extend([
            (12_000, cut("The bridge is ")),
            (14_000, cut("closed until ")),
            (16_000, says("nine.")),
        ]);
        let heard: Vec<u64> = (1..=26).map(|n| n * 800).collect();
        let (history, _, shown) = run_opened(true, None, streaming, steps, &heard);
        assert_eq!(history.last().unwrap().text(), "nine.");
        let told = "The bridge is closed until nine.";
        assert_eq!(shown, if streaming { told } else { "" });
    }
}

/// A part nobody wrote during still waits for the rest, as in a quiet room.
#[test]
fn a_part_of_news_nobody_wrote_during_still_gives_way_to_a_stop() {
    let mut steps: Vec<_> = (1..=5)
        .map(|n| (n * 2_000, says("The code is 4711.")))
        .collect();
    steps.extend([
        (12_000, cut("The code ")),
        (14_000, says("is 4711.")),
        (16_000, says("Not saying it.")),
    ]);
    let mut heard: Vec<u64> = (0..5).map(|n| n * 2_000 + 500).collect();
    heard.push(12_500);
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
        let mut steps: Vec<_> = (1..=5)
            .map(|n| (n * 2_000, says("The code is 4711.")))
            .collect();
        steps.extend([
            (11_000, failed),
            (13_000, says("The code is 4711.")),
            (15_000, says("Not saying it.")),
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
    let mut steps: Vec<_> = (1..=5)
        .map(|n| (n * 2_000, says("Shall I book it?")))
        .collect();
    steps.extend([
        (12_000, calls("Booking.", &[("b1", "book", json!({}))])),
        (14_000, says("Not booking it.")),
    ]);
    let heard: Vec<u64> = (0..6).map(|n| n * 2_000 + 500).collect();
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
