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
use ouro_core::waiting::{LOOK_AGAIN, NOT_SENT, Wait, Waiting};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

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

/// `send_message` (fails when its input says `fail`), `shell` and `rest`; logs every call that ran.
#[derive(Default)]
struct Tools {
    ran: Mutex<Vec<String>>,
    /// A tool this turn doesn't hold.
    without: Option<&'static str>,
}

impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut all = vec![
            ToolDescriptor::new("send_message", "send", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("shell", "run", json!({})).with_effect(Effect::Write, false),
            ToolDescriptor::new("track_promise", "save", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("rest", "end the turn", json!({})),
            ToolDescriptor::new("report_friction", "report", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("pay", "pay", json!({})).with_effect(Effect::Consequential, true),
        ];
        all.retain(|tool| Some(tool.name.as_str()) != self.without);
        all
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
        streams,
        wrote: false,
        guest: false,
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

/// A turn that is shown "go" again before it ends. An `Err` step fails the model call.
struct Look {
    waiting: Waiting,
    history: Vec<Message>,
    steps: Vec<Result<Vec<ModelEvent>, ModelError>>,
    step_budget: Option<u32>,
    /// The model call during which they write again.
    wrote_again: Option<usize>,
    /// What the turn is told as it reads the second look.
    news: Option<&'static str>,
    /// A tool the turn doesn't hold.
    without: Option<&'static str>,
}

impl Look {
    fn new(steps: Vec<Result<Vec<ModelEvent>, ModelError>>) -> Self {
        Self {
            waiting: ari(false),
            history: Vec::new(),
            steps,
            step_budget: None,
            wrote_again: None,
            news: None,
            without: None,
        }
    }

    /// Its final text, history, the calls that ran and what streamed.
    fn run(self) -> (String, Vec<Message>, Vec<String>, String) {
        struct Script {
            steps: Mutex<VecDeque<Result<Vec<ModelEvent>, ModelError>>>,
            until: Mutex<Option<usize>>,
        }
        impl ModelExecutor for Script {
            fn complete(
                &self,
                _: &ModelRequest,
                turn: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                let mut until = self.until.lock().unwrap();
                if *until == Some(0) {
                    turn.steer_said("and milk?", Vec::new(), 1);
                }
                *until = until.and_then(|n| n.checked_sub(1));
                let events = self
                    .steps
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("one call too many")?;
                Ok(Box::new(events.into_iter().map(Ok)))
            }
        }
        let model = Script {
            steps: Mutex::new(self.steps.into()),
            until: Mutex::new(self.wrote_again),
        };
        let tools = Tools {
            without: self.without,
            ..Tools::default()
        };
        let clock = ManualClock::new(0);
        let (hooks, policy, approvals, sink) = (
            Hooks::empty(),
            PolicyEngine::default(),
            MemoryApprovalStore::default(),
            MemorySink::default(),
        );
        let (redactor, rng, cancel) =
            (SecretRedactor::new(), SeqRng::default(), CancelToken::new());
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
        cfg.waiting = Some(self.waiting);
        cfg.rest_enabled = true;
        cfg.chat = Some(json!("c1"));
        cfg.step_budget = self.step_budget;
        let mut history = self.history;
        let mut shown = String::new();
        let theirs = |history: &[Message]| {
            let texts = history.iter().flat_map(|m| &m.content);
            let mut since = texts.rev().filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            });
            let new = since.find_map(|text| match text {
                "and milk?" => Some(true),
                _ => text.starts_with(LOOK_AGAIN).then_some(false),
            });
            match new {
                None => vec!["go".into()],
                Some(true) => vec!["and milk?".into()],
                Some(false) => Vec::new(),
            }
        };
        let mut show = |piece: &str| shown.push_str(piece);
        let mut left = self.news;
        let mut news = |history: &[Message]| {
            let looks = theirs(history).is_empty();
            let told = if looks { left.take() } else { None };
            Ok(told.map(String::from).into_iter().collect())
        };
        let observer = TurnObserver {
            on_delta: Some(&mut show),
            news: Some(&mut news),
            their_words: Some(&theirs),
            ..TurnObserver::default()
        };
        // A pickup opens with the evidence the daemon puts before its prompt.
        let opening = if history.is_empty() {
            Message::user_text("go")
        } else {
            let evidence = "<turn_context>\ntime_utc: noon\n</turn_context>";
            Message::user(vec![
                ContentBlock::text(evidence),
                ContentBlock::text(GO_ON),
            ])
        };
        let opening = Message {
            id: history.first().and_then(|m| m.id.clone()),
            ..opening
        };
        let out = run_turn_observed(&deps, &cfg, &mut history, opening, observer).unwrap();
        let TurnOutcome::Completed { text, .. } = out else {
            panic!("{out:?}");
        };
        assert!(
            model.steps.lock().unwrap().is_empty(),
            "a step was not used"
        );
        let ran = tools.ran.lock().unwrap().clone();
        (text, history, ran, shown)
    }
}

fn rest(id: &str) -> (&str, &'static str, Value) {
    (id, "rest", json!({"reason": "answered"}))
}

#[test]
fn a_reply_goes_out_whole_with_what_a_second_look_adds() {
    let steps = vec![
        Ok(says("The van is back at 10.")),
        Ok(says("Marek comes Wednesday.")),
    ];
    let (text, history, _, shown) = Look::new(steps).run();
    assert_eq!(text, "The van is back at 10.\n\nMarek comes Wednesday.");
    assert_eq!(shown, "The van is back at 10.");
    assert!(
        history[2]
            .text()
            .contains("Ari wrote:\n- \"go\"\nYour reply goes out")
    );
    // A restart after the turn ended finds the same reply, and an earlier turn's isn't in it.
    let later = [
        &history[..],
        &[Message::user_text("and?"), Message::assistant_text("Yes.")],
    ]
    .concat();
    assert_eq!(finished_reply(&history), Some(text));
    assert_eq!(finished_reply(&later).as_deref(), Some("Yes."));

    // What it wrote beside a call is part of the reply, and the rest that ends it isn't recorded.
    let steps = vec![
        Ok(says("Lovely.")),
        Ok(calls("Marek comes Wednesday.", &[shell("save")])),
        Ok(calls("", &[rest("r")])),
    ];
    let (text, history, ran, _) = Look::new(steps).run();
    assert_eq!(text, "Lovely.\n\nMarek comes Wednesday.");
    assert_eq!(ran, ["save"]);
    assert_eq!(finished_reply(&history), Some(text));
}

#[test]
fn a_reply_written_again_in_a_second_look_goes_out_once() {
    for (again, whole) in [
        ("Yes. ", "Yes."),
        ("Yes.\n\nMarek has the key.", "Yes.\n\nMarek has the key."),
        ("Yes. And no.", "Yes.\n\nYes. And no."),
    ] {
        let (text, history, ..) = Look::new(vec![Ok(says("Yes.")), Ok(says(again))]).run();
        assert_eq!(text, whole);
        assert_eq!(finished_reply(&history).as_deref(), Some(whole));
    }
}

#[test]
fn a_rest_that_also_does_something_still_runs_after_a_reply() {
    let react = ("r", "rest", json!({"reason": "answered", "react": "heart"}));
    let steps = vec![Ok(says("Lovely.")), Ok(calls("", &[react]))];
    let (text, history, ran, _) = Look::new(steps).run();
    assert_eq!((text.as_str(), ran), ("Lovely.", vec!["r".to_string()]));
    assert_eq!(finished_reply(&history).as_deref(), Some("Lovely."));
}

#[test]
fn a_second_look_that_adds_nothing_leaves_nothing_in_the_conversation() {
    let looked = |history: &[Message]| history.iter().any(|m| m.text().contains(LOOK_AGAIN));
    let failed = || Err(ModelError::Invalid("down".into()));
    for end in [
        Ok(calls("", &[rest("r")])),
        Ok(says("NO_REPLY")),
        Ok(says("Yes.")),
        failed(),
    ] {
        let (text, history, ..) = Look::new(vec![Ok(says("Yes.")), end]).run();
        assert_eq!(text, "Yes.");
        assert_eq!(history.len(), 2, "{history:?}");
        assert_eq!(finished_reply(&history), Some(text));
    }
    // A put-off rest leaves only the one that ran, with what it did.
    let react = (
        "r2",
        "rest",
        json!({"reason": "answered", "react": "heart"}),
    );
    let steps = vec![Ok(calls("", &[rest("r1")])), Ok(calls("", &[react]))];
    let (_, history, ran, _) = Look::new(steps).run();
    assert_eq!((history.len(), ran), (3, vec!["r2".to_string()]));
    assert_eq!(history[1].tool_uses()[0].0, "r2");
    // One that did something stays, as does a rest beside a call that ran.
    for steps in [
        vec![
            Ok(says("Yes.")),
            Ok(calls("", &[shell("save")])),
            Ok(calls("", &[rest("r")])),
        ],
        vec![
            Ok(calls("", &[shell("save"), rest("r1")])),
            Ok(calls("", &[rest("r2")])),
        ],
    ] {
        let (_, history, ran, _) = Look::new(steps).run();
        assert!(looked(&history), "{history:?}");
        assert!(ran.contains(&"save".to_string()));
    }
}

#[test]
fn a_rest_waits_for_one_second_look() {
    let steps = vec![
        Ok(calls("", &[word("w", false), rest("r1")])),
        Ok(calls("", &[word("more", false)])),
        Ok(calls("", &[rest("r2")])),
    ];
    let (text, history, ran, _) = Look::new(steps).run();
    assert_eq!(ran, ["w", "more", "r2"]);
    assert_eq!(text, ouro_core::SILENT_REPLY);
    assert_eq!(
        finished_reply(&history).as_deref(),
        Some(ouro_core::SILENT_REPLY)
    );
}

#[test]
fn a_text_after_a_word_gets_the_hand_back_and_the_second_look_together() {
    let steps = vec![
        Ok(calls("", &[word("w", false)])),
        Ok(says("Your flight is at 4.")),
        Ok(calls("", &[word("answer", false)])),
        Ok(calls("", &[rest("r")])),
    ];
    let (text, history, ran, _) = Look::new(steps).run();
    assert_eq!(ran, ["w", "answer", "r"]);
    assert_eq!(text, ouro_core::SILENT_REPLY);
    let back = &history[4].content;
    assert!(
        matches!(&back[..], [ContentBlock::Text { text: a, .. }, ContentBlock::Text { text: b, .. }]
        if a == NOT_SENT && b.starts_with(LOOK_AGAIN)),
        "{back:?}"
    );
}

#[test]
fn a_finished_reply_goes_out_whatever_the_second_look_sends() {
    let steps = vec![
        Ok(says("The van is back at 10.")),
        Ok(calls("", &[word("w", false)])),
        Ok(calls("", &[rest("r")])),
    ];
    let (text, history, ran, _) = Look::new(steps).run();
    assert_eq!(
        (text.as_str(), ran),
        ("The van is back at 10.", vec!["w".into()])
    );
    assert_eq!(held_reply(&history), Some(text));
    assert!(lines(&history).is_empty(), "nobody is still waiting for it");
}

#[test]
fn a_finished_reply_does_not_wait_for_an_approval() {
    let steps = vec![
        Ok(says("Lovely.")),
        Ok(calls("", &[("p", "pay", json!({"amount": 5}))])),
        Ok(says("Shall I pay Marek?")),
    ];
    let (text, _, ran, _) = Look::new(steps).run();
    assert_eq!(text, "Lovely.\n\nShall I pay Marek?");
    assert!(ran.is_empty());
}

#[test]
fn someone_who_writes_again_gets_the_finished_reply_first() {
    let save = || calls("", &[("p", "track_promise", json!({"words": "milk"}))]);
    // While it wrote the reply, and while it looked: the look has its one step either way.
    for wrote_again in [0, 1] {
        let mut look = Look::new(vec![Ok(says("The van is back at 10.")), Ok(save())]);
        look.wrote_again = Some(wrote_again);
        let (text, history, ran, _) = look.run();
        assert_eq!(text, "The van is back at 10.");
        assert_eq!(ran, ["p"], "the ask is saved");
        // Unread, so the host gives it a turn of its own.
        assert!(!history.iter().any(|m| m.text().contains("and milk?")));
    }
    let failed = Err(ModelError::Invalid("down".into()));
    let mut look = Look::new(vec![Ok(says("The van is back at 10.")), failed]);
    look.wrote_again = Some(0);
    assert_eq!(look.run().0, "The van is back at 10.");
    let cut = vec![
        ModelEvent::TextDelta("Marek has ".into()),
        ModelEvent::Stop(StopReason::MaxTokens),
    ];
    let steps = [says("The van is back at 10."), cut, says("the key.")];
    let mut look = Look::new(steps.map(Ok).into());
    look.wrote_again = Some(0);
    assert_eq!(look.run().0, "The van is back at 10.\n\nMarek has the key.");
}

#[test]
fn a_heart_goes_out_when_the_second_look_fails() {
    let react = ("r", "rest", json!({"reason": "answered", "react": "heart"}));
    let failed = Err(ModelError::Invalid("down".into()));
    let (text, history, ran, _) = Look::new(vec![Ok(calls("", &[react])), failed]).run();
    assert_eq!(text, ouro_core::SILENT_REPLY);
    assert_eq!(ran.len(), 1);
    let (_, name, input) = history[history.len() - 2].tool_uses()[0];
    assert_eq!((name, &input["react"]), ("rest", &json!("heart")));
}

/// A job that ended meanwhile is marked as told once an assistant message follows its news.
#[test]
fn news_a_failed_second_look_never_answered_stays_unanswered() {
    let news = "A job you handed off is over.";
    let failed = || Err(ModelError::Invalid("down".into()));
    let answered = |history: &[Message]| {
        let mut after = history.iter().skip_while(|m| !m.text().contains(news));
        assert!(after.next().is_some(), "the news is gone: {history:?}");
        after.any(|m| m.role == Role::Assistant)
    };
    let told = |steps| {
        let mut look = Look::new(steps);
        look.news = Some(news);
        look.run()
    };
    let wrote = || Ok(calls("", &[word("w", false), rest("r1")]));
    let (text, history, ran, _) = told(vec![wrote(), failed()]);
    assert_eq!((text.as_str(), ran.len()), (ouro_core::SILENT_REPLY, 2));
    assert!(!answered(&history), "{history:?}");
    assert_eq!(
        finished_reply(&history).as_deref(),
        Some(ouro_core::SILENT_REPLY)
    );
    // The model did answer it here.
    let (_, history, ..) = told(vec![wrote(), Ok(calls("", &[rest("r2")]))]);
    assert!(answered(&history), "{history:?}");
}

#[test]
fn a_heart_goes_out_when_the_second_look_ends_with_a_bare_rest() {
    let heart = json!({"reason": "answered", "react": "heart", "react_to": "m1"});
    let react = || Ok(calls("", &[("r1", "rest", heart.clone())]));
    let bare = || Ok(calls("", &[rest("r2")]));
    let endings = [
        vec![bare()],
        vec![Ok(says("NO_REPLY"))],
        vec![Ok(calls("", &[word("more", false)])), bare()],
        // The failed send skips the `rest` beside it.
        vec![Ok(calls("", &[word("more", true), rest("r")])), bare()],
    ];
    for ending in endings {
        let steps = std::iter::once(react()).chain(ending).collect();
        let (text, history, ran, _) = Look::new(steps).run();
        assert_eq!(text, ouro_core::SILENT_REPLY);
        assert!(!ran.contains(&"r1".to_string()), "{ran:?}");
        let (_, name, input) = history[history.len() - 2].tool_uses()[0];
        assert_eq!((name, input), ("rest", &heart));
    }
}

#[test]
fn a_put_off_rest_that_fails_can_be_corrected() {
    let bad = ("r1", "rest", json!({"reason": "answered", "fail": true}));
    let steps = [vec![bad], vec![rest("r2")], vec![rest("r3")]];
    let steps = steps.iter().map(|step| Ok(calls("", step))).collect();
    let (text, _, ran, _) = Look::new(steps).run();
    assert_eq!(text, ouro_core::SILENT_REPLY);
    assert_eq!(ran, ["r2", "r3"]);
}

/// Their next message can share a message with the hand-back, in a group too.
#[test]
fn an_answer_to_what_they_said_after_a_hand_back_is_not_lost() {
    let mut group = ari(false);
    group.who = None;
    let (history, ran) = run_hearing(
        Some(group),
        false,
        vec![
            (1_000, calls("", &[word("w", false)])),
            (2_000, says("Your flight is at 4.")),
            (3_000, says("NO_REPLY")),
        ],
        &[2_000],
    );
    assert_eq!(ran, ["w"]);
    assert!(history[4].text().contains("and this"), "{:?}", history[4]);
    let (history, _) = run_hearing(
        Some(Waiting {
            who: None,
            ..ari(false)
        }),
        false,
        vec![
            (1_000, calls("", &[word("w", false)])),
            (2_000, says("Your flight is at 4.")),
            (3_000, says("And yes to this.")),
            (4_000, says("NO_REPLY")),
        ],
        &[2_000],
    );
    assert!(history[6].text().starts_with(NOT_SENT), "{:?}", history[6]);
}

#[test]
fn a_failed_second_look_changes_nothing() {
    let reply = || Ok(says("The van is back at 10."));
    let failed = Err(ModelError::Invalid("down".into()));
    let (text, ..) = Look::new(vec![reply(), failed]).run();
    assert_eq!(text, "The van is back at 10.");
    // An empty answer has nothing to add, and the last step a turn may take is its reply.
    let (text, ..) = Look::new(vec![reply(), Ok(says(""))]).run();
    assert_eq!(text, "The van is back at 10.");
    let last = Look {
        step_budget: Some(1),
        ..Look::new(vec![reply()])
    };
    let (text, history, ..) = last.run();
    assert_eq!(
        (text.as_str(), history.len()),
        ("The van is back at 10.", 2)
    );
}

#[test]
fn a_restart_during_the_second_look_keeps_the_reply() {
    let (_, mut history, ..) = Look::new(vec![
        Ok(says("The van is back at 10.")),
        Ok(says("Marek comes Friday.")),
    ])
    .run();
    // Stopped before the second look's answer was saved.
    let looked = history
        .iter()
        .rposition(|m| m.text().starts_with(LOOK_AGAIN))
        .unwrap();
    history.truncate(looked + 1);
    assert_eq!(finished_reply(&history), None);
    // One picked up that adds nothing leaves no word of a reply still owed.
    let quiet = Look {
        history: history.clone(),
        ..Look::new(vec![Ok(says("NO_REPLY"))])
    };
    let (text, quiet, ..) = quiet.run();
    assert_eq!(text, "The van is back at 10.");
    assert_eq!(quiet, history[..2]);
    let again = Look {
        history,
        ..Look::new(vec![Ok(says("Marek comes Wednesday."))])
    };
    let (text, _, _, shown) = again.run();
    assert_eq!(text, "The van is back at 10.\n\nMarek comes Wednesday.");
    assert_eq!(shown, "The van is back at 10.");
}

#[test]
fn a_guest_is_told_the_way_to_keep_an_ask_that_a_guest_has() {
    let theirs = ["go".to_string()];
    let kit = Waiting {
        guest: true,
        ..ari(false)
    };
    let look = kit.look_again(&theirs, true, false, false, false).unwrap();
    assert!(
        look.contains("schedule_task") && !look.contains("track_promise"),
        "{look}"
    );
    let nora = ari(false)
        .look_again(&theirs, true, false, false, false)
        .unwrap();
    assert!(
        nora.contains("track_promise") && !nora.contains("schedule_task"),
        "{nora}"
    );
}

/// The second look the turn was shown, whether or not it is kept.
fn looked_at(history: &[Message]) -> String {
    let look = |m: &Message| m.text().contains(LOOK_AGAIN).then(|| m.text());
    history.iter().find_map(look).expect("a second look")
}

#[test]
fn a_tool_that_let_the_turn_down_is_offered_as_a_report() {
    let report = || ("r", "report_friction", json!({"component": "shell"}));
    let steps = vec![
        Ok(calls("", &[shell("s")])),
        Ok(says("I couldn't see that.")),
        Ok(calls("I've reported it.", &[report()])),
        Ok(calls("", &[rest("done")])),
    ];
    let (text, history, ran, _) = Look::new(steps).run();
    assert!(looked_at(&history).contains("report_friction"));
    assert_eq!(ran, ["s", "r"]);
    assert_eq!(text, "I couldn't see that.\n\nI've reported it.");
}

#[test]
fn a_report_is_not_offered_when_no_tool_was_used_or_one_was_made() {
    let kept = || Ok(calls("", &[word("more", false)]));
    let end = || Ok(calls("", &[rest("done")]));
    let quiet = vec![Ok(says("At 10.")), kept(), end()];
    let only_wrote = vec![Ok(calls("", &[word("w", false), rest("r")])), kept(), end()];
    let made = json!({"component": "shell"});
    let reported = vec![
        Ok(calls("", &[shell("s"), ("r", "report_friction", made)])),
        Ok(says("I've reported it.")),
        kept(),
        end(),
    ];
    for steps in [quiet, only_wrote, reported] {
        let (_, history, ..) = Look::new(steps).run();
        let look = looked_at(&history);
        assert!(!look.contains("report_friction"), "{look}");
    }
}

#[test]
fn a_look_at_a_report_is_not_one_and_a_turn_that_cannot_report_is_not_told_to() {
    let steps = || {
        let check = (
            "c",
            "report_friction",
            json!({"check": "0123456789abcdef", "component": ""}),
        );
        vec![
            Ok(calls("", &[shell("s"), check])),
            Ok(says("I couldn't see that.")),
            Ok(calls("", &[word("more", false)])),
            Ok(calls("", &[rest("done")])),
        ]
    };
    for (without, offered) in [(None, true), (Some("report_friction"), false)] {
        let mut look = Look::new(steps());
        look.without = without;
        let (_, history, ..) = look.run();
        assert_eq!(looked_at(&history).contains("report_friction"), offered);
    }
}

/// They write again during the look, so the turn is shown their new words in a look of its own.
#[test]
fn what_let_the_turn_down_is_offered_once() {
    let rested = |id: &str| Ok(calls("", &[rest(id)]));
    let mut look = Look::new(vec![
        Ok(calls("", &[shell("s")])),
        rested("r1"),
        Ok(calls("", &[word("w", false)])),
        rested("r2"),
        Ok(calls("", &[word("more", false)])),
        rested("r3"),
    ]);
    look.wrote_again = Some(2);
    let (_, history, ..) = look.run();
    let looks: Vec<_> = (history.iter().map(Message::text))
        .filter(|text| text.contains(LOOK_AGAIN))
        .map(|text| text.contains("report_friction"))
        .collect();
    assert_eq!(looks, [true, false]);
}

#[test]
fn a_turn_that_goes_on_after_a_restart_still_offers_what_let_it_down_before() {
    let ask = |id: &str, text: &str| Message::user_text(text).with_id(format!("turn:{id}"));
    let used = |tool: &str, input: Value| {
        [
            Message::assistant(vec![ContentBlock::tool_use("a", tool, input)]),
            Message::user(vec![ContentBlock::tool_result("a", "half of it", false)]),
        ]
    };
    let look = |history: Vec<Message>| {
        let mut look = Look::new(vec![
            Ok(says("I couldn't see that.")),
            Ok(calls("", &[word("more", false)])),
            Ok(calls("", &[rest("done")])),
        ]);
        look.history = history;
        looked_at(&look.run().1)
    };
    let mut cut_off = vec![ask("k", "go")];
    cut_off.extend(used("shell", json!({})));
    assert!(look(cut_off.clone()).contains("report_friction"));
    cut_off.extend(used("report_friction", json!({"component": "shell"})));
    assert!(!look(cut_off).contains("report_friction"));
}

/// Two turns of a chat were cut off, and the other was picked up and answered first.
#[test]
fn forgetting_a_quiet_look_keeps_what_another_turn_answered() {
    let look = format!("{LOOK_AGAIN} Ari wrote:\n- \"go\"]");
    let history = vec![
        Message::user_text("go").with_id(format!("{TURN_MARK}van")),
        Message::assistant_text("At 10."),
        Message::user_text(look),
        Message::user_text(GO_ON).with_id(format!("{TURN_MARK}milk")),
        Message::assistant_text("Milk is on the list."),
    ];
    let (text, history, ..) = Look {
        history,
        ..Look::new(vec![Ok(says("NO_REPLY"))])
    }
    .run();
    assert_eq!(text, "At 10.");
    let kept = |m: &Message| m.text() == "Milk is on the list.";
    assert!(history.iter().any(kept), "{history:?}");
}
