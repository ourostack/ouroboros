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
use ouro_core::waiting::{NOT_SENT, SAID_EARLY, Wait, Waiting};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// An early word to them, or a note from another session, and when.
#[derive(Clone, Copy)]
enum Early {
    Word(u64),
    Note(u64),
}

/// Each scripted step moves the clock to its time (ms since the turn started) before replying.
struct Steps {
    clock: Arc<ManualClock>,
    /// When they send each message that joins the turn, during the step after it.
    heard: Mutex<VecDeque<u64>>,
    /// What reaches the turn unasked, during the step after it.
    early: Mutex<Option<Early>>,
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
        let mut early = self.early.lock().unwrap();
        match early.take_if(|early| matches!(early, Early::Word(t) | Early::Note(t) if *t <= at)) {
            Some(Early::Word(sent)) => {
                let words = "[you sent: Checking the van times.]";
                turn.early_word(words, Some("send:word:1"), sent);
            }
            Some(Early::Note(_)) => {
                turn.steer_note("the build finished", Some("n1"), false);
            }
            None => {}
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
            ToolDescriptor::new("rest", "end the turn", json!({})),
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
    run_with(waiting, streaming, steps, heard, None)
}

/// [`run_hearing`], while `early` reaches the turn.
fn run_with(
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
    early: Option<Early>,
) -> (Vec<Message>, Vec<String>) {
    let rests = steps.iter().flat_map(|(_, events)| events).any(|event| {
        matches!(event, ModelEvent::Block(ContentBlock::ToolUse { name, .. }) if name == "rest")
    });
    let clock = Arc::new(ManualClock::new(0));
    let model = Steps {
        clock: Arc::clone(&clock),
        heard: Mutex::new(heard.iter().copied().collect()),
        early: Mutex::new(early),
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
    cfg.rest_enabled = rests;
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

/// A first call that took minutes wrote "on it" without knowing that they had been told as much.
/// Its other work runs, and so does a send that says more or that it rests after.
#[test]
fn a_line_written_before_it_knew_of_the_early_word_is_handed_back() {
    let sends = |more: Value| {
        let mut send = word("w1", false);
        for (key, value) in more.as_object().unwrap() {
            send.2[key] = value.clone();
        }
        let steps = vec![
            (180_000, calls("", &[send, shell("s1")])),
            (190_000, calls("", &[word("w2", false)])),
            (200_000, says("NO_REPLY")),
        ];
        run_with(
            Some(ari(false)),
            false,
            steps,
            &[],
            Some(Early::Word(8_000)),
        )
    };
    let (history, ran) = sends(json!({}));
    assert_eq!(ran, ["s1", "w2"]);
    let results = history.iter().flat_map(|m| &m.content);
    let skipped = results.filter(|block| format!("{block:?}").contains(&SAID_EARLY[..40]));
    assert_eq!(skipped.count(), 1);
    assert_eq!(
        lines(&history)[0],
        "[Ari has waited 3 min for your reply; you last wrote to them 2 min ago.]"
    );
    let told = |m: &Message| m.role == Role::User && m.text().contains("Checking the van times.");
    assert!(history.iter().any(told));

    for more in [
        json!({"text": "The van leaves the depot at two. ".repeat(12)}),
        json!({"attachments": ["van.pdf"]}),
    ] {
        assert_eq!(sends(more).1, ["w1", "s1", "w2"]);
    }
}

/// Another session's note keeps a turn from resting until it is read. An early word doesn't.
#[test]
fn a_turn_that_answers_and_rests_isnt_kept_going_by_the_early_word() {
    let rests = |id: &'static str| calls("", &[word("w1", false), (id, "rest", json!({}))]);
    let steps = vec![(180_000, rests("r1"))];
    let (_, ran) = run_with(
        Some(ari(false)),
        false,
        steps,
        &[],
        Some(Early::Word(8_000)),
    );
    assert_eq!(ran, ["w1", "r1"]);

    let steps = vec![
        (180_000, rests("r1")),
        (190_000, calls("", &[("r2", "rest", json!({}))])),
    ];
    let (_, ran) = run_with(
        Some(ari(false)),
        false,
        steps,
        &[],
        Some(Early::Note(8_000)),
    );
    assert_eq!(ran, ["w1", "r2"]);
}
