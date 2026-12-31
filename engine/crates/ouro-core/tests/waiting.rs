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
use std::sync::{Arc, Mutex};

/// Each scripted step moves the clock to its time (ms since the turn started) before replying.
struct Steps {
    clock: Arc<ManualClock>,
    requests: Mutex<Vec<ModelRequest>>,
    /// When they send each message that joins the turn, during the step after it.
    heard: Mutex<VecDeque<u64>>,
    steps: Mutex<VecDeque<(u64, Vec<ModelEvent>)>>,
}

impl ModelExecutor for Steps {
    fn complete(
        &self,
        request: &ModelRequest,
        turn: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.requests.lock().unwrap().push(request.clone());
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

/// `send_message` (fails when its input says `fail`), `shell` and `rest`; logs every call.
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
            ToolDescriptor::new("rest", "quiet", json!({})),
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
        tried: false,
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
    let (history, ran, _) = run_recording(waiting, streaming, steps, heard, false);
    (history, ran)
}

fn run_recording(
    waiting: Option<Waiting>,
    streaming: bool,
    steps: Vec<(u64, Vec<ModelEvent>)>,
    heard: &[u64],
    rest_enabled: bool,
) -> (Vec<Message>, Vec<String>, Vec<ModelRequest>) {
    let clock = Arc::new(ManualClock::new(0));
    let model = Steps {
        clock: Arc::clone(&clock),
        requests: Mutex::default(),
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
    let requests = model.requests.lock().unwrap().clone();
    (history, ran, requests)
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
fn rest_knows_reported_sends_before_the_first_choice_and_after_tools() {
    let (_, ran, requests) = run_recording(
        Some(ari(false)),
        false,
        vec![
            (20_000, calls("", &[shell("s1")])),
            (30_000, calls("", &[word("failed", true)])),
            (40_000, calls("", &[word("sent", false)])),
            (45_000, calls("", &[("quiet", "rest", json!({}))])),
        ],
        &[],
        true,
    );
    assert_eq!(ran, ["s1", "failed", "sent", "quiet"]);
    let doors = requests
        .iter()
        .map(|req| {
            req.tools
                .iter()
                .find(|tool| tool.name == QUIET_MODEL_TOOL)
                .unwrap()
                .description
                .as_str()
        })
        .collect::<Vec<_>>();
    assert_eq!(doors.len(), 4);
    assert!(
        doors[..3]
            .iter()
            .all(|door| door.starts_with("No send_message has reported success"))
    );
    assert!(doors[3].starts_with("send_message reported success"));
    // A failed send may have arrived all the same, so final text is offered only before any try.
    let offers: Vec<bool> = doors.iter().map(|door| door.contains(FINAL_TEXT)).collect();
    assert_eq!(offers, [true, true, false, false], "{doors:?}");
}

const FINAL_TEXT: &str = "write the answer as your final text, which is sent there";

/// What the quiet tool said in each request.
fn quiet_doors(requests: &[ModelRequest]) -> Vec<&str> {
    let doors = requests.iter().flat_map(|req| &req.tools);
    doors
        .filter(|tool| tool.name == QUIET_MODEL_TOOL)
        .map(|tool| tool.description.as_str())
        .collect()
}

/// A turn in the thread `m-7` is in.
fn in_thread() -> Waiting {
    Waiting {
        thread: Some("m-7".into()),
        ..ari(false)
    }
}

/// Final text goes where the message that opened the turn was written, so the model is told that
/// place and that a message from anywhere else needs `send_message`.
#[test]
fn rest_names_the_thread_or_main_chat_final_text_goes_to() {
    let from_thread = [
        "To answer in the thread this turn opened in, write the answer",
        "Answer a message from anywhere else in the chat with send_message",
    ];
    let from_main_chat = [
        "To answer in the main chat, write the answer",
        "headed `replying to` gets its answer in its thread, with send_message and in_reply_to",
    ];
    for (waiting, heard, says) in [
        (in_thread(), &[][..], from_thread),
        (ari(false), &[10_000][..], from_main_chat),
    ] {
        let (_, _, requests) = run_recording(
            Some(waiting),
            false,
            vec![
                (20_000, calls("", &[shell("s1")])),
                (30_000, calls("", &[("quiet", "rest", json!({}))])),
            ],
            heard,
            true,
        );
        let doors = quiet_doors(&requests);
        assert_eq!(doors.len(), 2);
        for door in doors {
            for part in says {
                assert!(door.contains(part), "{door}");
            }
        }
    }
}

/// Only a try where the final text goes may have been the answer. After a confirmed send anywhere
/// in the chat, final text goes nowhere.
#[test]
fn rest_offers_final_text_until_a_send_was_tried_where_it_goes() {
    for (thread, to, offered) in [
        (None, None, false),
        (None, Some("m-7"), true),
        (Some("m-7"), Some("m-7"), false),
        (Some("m-7"), Some("m-9"), true),
        (Some("m-7"), None, true),
    ] {
        for fails in [true, false] {
            let (id, name, mut input) = word("w1", fails);
            input["in_reply_to"] = json!(to);
            let waiting = Waiting {
                thread: thread.map(str::to_string),
                ..ari(false)
            };
            let steps = vec![
                (20_000, calls("", &[(id, name, input)])),
                (30_000, calls("", &[("quiet", "rest", json!({}))])),
            ];
            let (_, _, requests) = run_recording(Some(waiting), false, steps, &[], true);
            let door = quiet_doors(&requests)[1];
            assert_eq!(
                door.contains(FINAL_TEXT),
                fails && offered,
                "{to:?}: {door}"
            );
            let way = match thread {
                Some(_) => "send_message with in_reply_to \"m-7\" takes it there",
                None => "send_message with no in_reply_to takes it there",
            };
            assert_eq!(door.contains(way), !fails, "{to:?}: {door}");
        }
    }
}

/// A send an earlier attempt tried may have arrived, though nothing confirmed it.
#[test]
fn rest_does_not_offer_final_text_after_an_earlier_attempts_unconfirmed_send() {
    let waiting = Waiting {
        tried: true,
        ..ari(false)
    };
    let quiet = vec![(0, calls("", &[("quiet", "rest", json!({}))]))];
    let (_, _, requests) = run_recording(Some(waiting), false, quiet, &[], true);
    let doors = quiet_doors(&requests);
    assert!(
        doors[0].starts_with("No send_message has reported success"),
        "{doors:?}"
    );
    assert!(!doors[0].contains("final text"), "{doors:?}");
}

#[test]
fn rest_does_not_invent_delivery_from_wait_timing_or_streaming() {
    for (waiting, expected) in [
        (
            Some(Waiting {
                wrote: true,
                ..ari(false)
            }),
            "send_message reported success",
        ),
        (Some(ari(true)), "quiet"),
        (
            Some(Waiting {
                who: None,
                ..ari(false)
            }),
            "quiet",
        ),
        (None, "quiet"),
    ] {
        let (_, ran, requests) = run_recording(
            waiting,
            false,
            vec![(0, calls("", &[("quiet", "rest", json!({}))]))],
            &[],
            true,
        );
        assert_eq!(ran, ["quiet"]);
        let door = &requests[0]
            .tools
            .iter()
            .find(|tool| tool.name == QUIET_MODEL_TOOL)
            .unwrap()
            .description;
        assert!(door.starts_with(expected), "{door}");
        assert!(
            !door.contains("not written") && !door.contains("has waited"),
            "{door}"
        );
    }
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
            "[Ari has waited 30 s for your reply; you last wrote to them 0 s ago. Only send_message reaches them now, so send anything more with it, then choose no reply.]",
            "[Ari has waited 90 s for your reply; you last wrote to them 60 s ago. Only send_message reaches them now, so send anything more with it, then choose no reply.]",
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
