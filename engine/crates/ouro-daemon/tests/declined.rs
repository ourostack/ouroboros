//! A turn that the usual model's safety check declined goes on as a summary that the stand-in wrote,
//! with less detail each time it is declined again, and then it is left out (ouroboros#6542). Only
//! after that does one older stretch go the same way. Every chat and model here is made up: the
//! usual model stops on the word "marble".

use crate::patience::until_some;
use ouro_core::outside::mark;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, ManualClock, Message, ModelError, ModelEvent,
    ModelExecutor, ModelFallback, ModelRequest, ModelStream, StopReason, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, TriedModel, Trust,
};
use ouro_daemon::{Daemon, TurnReport, TurnRequest};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USUAL: &str = "claude-opus-5.6";
const STAND_IN: &str = "claude-opus-5.5";
const NEXT: &str = "claude-opus-5";
const WORD: &str = "marble";
const CHAT: &str = "cli:garden";
/// What the stand-in writes, by how many summaries have failed.
const SUMMARIES: [&str; 3] = [
    "Robin asked which stone suits the path; slate was chosen, and a quote was promised by Friday.",
    "Robin asked about stone for the path and was promised a quote.",
    "About stone for the path.",
];

/// The usual model and the one that stands in for it.
struct Models {
    /// Which old turns the stand-in picks.
    picks: Mutex<Value>,
    /// What it says in place of a summary.
    instead: Mutex<Option<Result<String, ModelError>>>,
    /// Who is asked after the stand-in, in order.
    then: Mutex<Vec<String>>,
    /// The stand-ins that won't take what is asked behind the chat, each with its error.
    unwilling: Mutex<Vec<(&'static str, ModelError)>>,
    /// Whether no stand-in can be reached for the chat itself.
    out_of_reach: Mutex<bool>,
    /// What its next summaries wait for, one each.
    held: Mutex<VecDeque<Receiver<()>>>,
    /// Whether the usual model stops on the word.
    strict: Mutex<bool>,
    /// Whether it stops even without the word.
    always_stops: Mutex<bool>,
    seen: Mutex<Vec<ModelRequest>>,
}

fn stream(events: Vec<ModelEvent>) -> Result<ModelStream, ModelError> {
    Ok(Box::new(events.into_iter().map(Ok)))
}

fn says(text: &str) -> Result<ModelStream, ModelError> {
    stream(vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ])
}

fn question(request: &ModelRequest) -> String {
    request.messages.last().unwrap().text()
}

fn asks_to_pick(request: &ModelRequest) -> bool {
    question(request).contains("{\"first\": null}")
}

/// Which summary this asks for, from 0, if it does.
fn asks_for(request: &ModelRequest) -> Option<usize> {
    let asked = question(request);
    asked.contains("{\"summary\": ").then(|| {
        let levels = [
            "short summary",
            "two or three sentences",
            "one or two lines",
        ];
        levels.iter().position(|how| asked.contains(how)).unwrap()
    })
}

fn is_of_the_chat(request: &ModelRequest) -> bool {
    !asks_to_pick(request) && asks_for(request).is_none()
}

fn words(request: &ModelRequest) -> String {
    serde_json::to_string(&request.messages).unwrap()
}

impl Models {
    /// Names the next one in the list when a stand-in declines, as a provider does.
    fn takes(&self, request: &ModelRequest) -> Result<(), ModelError> {
        let asked = request.asked_model();
        let unwilling = self.unwilling.lock().unwrap();
        let Some((_, error)) = unwilling.iter().find(|(model, _)| *model == asked) else {
            return Ok(());
        };
        let mut fallback = request.fallback.clone().unwrap();
        let ModelError::Refused(why) = error else {
            return Err(error.clone());
        };
        if fallback.then.is_empty() {
            return Err(error.clone());
        }
        fallback.tried.push(TriedModel {
            model: asked.into(),
            outcome: why.to_string(),
            said: None,
        });
        fallback.to = fallback.then.remove(0);
        fallback.answered = false;
        Err(ModelError::RefusedForNow {
            category: "cyber".into(),
            fallback: Box::new(fallback),
        })
    }
}

impl ModelExecutor for Models {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(request.clone());
        cancel.dispatch_model(request.asked_model(), None, None);
        if !is_of_the_chat(request) {
            self.takes(request)?;
        }
        if asks_to_pick(request) {
            return says(&self.picks.lock().unwrap().to_string());
        }
        if let Some(level) = asks_for(request) {
            let held = self.held.lock().unwrap().pop_front();
            if let Some(held) = held {
                held.recv().unwrap();
            }
            let instead = self.instead.lock().unwrap().clone();
            let summary = json!({"summary": SUMMARIES[level]}).to_string();
            return says(&instead.unwrap_or(Ok(summary))?);
        }
        let strict = *self.strict.lock().unwrap();
        let stops = *self.always_stops.lock().unwrap() || strict && words(request).contains(WORD);
        if request.fallback.is_none() && stops {
            return Err(ModelError::RefusedForNow {
                category: "cyber".into(),
                fallback: Box::new(ModelFallback {
                    from: USUAL.into(),
                    to: STAND_IN.into(),
                    answered: false,
                    tried: vec![TriedModel {
                        model: USUAL.into(),
                        outcome: "cyber".into(),
                        said: None,
                    }],
                    then: self.then.lock().unwrap().clone(),
                }),
            });
        }
        if request.fallback.is_some() && *self.out_of_reach.lock().unwrap() {
            return Err(ModelError::Unavailable("gone".into()));
        }
        let last = request.messages.last().unwrap();
        let asked = last.text();
        match asked.split_once("CALL ") {
            Some((_, call)) => {
                let (name, input) = call.split_once(' ').unwrap();
                let input = serde_json::from_str(input.trim()).unwrap();
                stream(vec![
                    ModelEvent::Block(ContentBlock::tool_use("c1", name, input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ])
            }
            _ => says("Noted."),
        }
    }
}

/// A tool that waits for a person's yes.
struct Pays;

impl ToolExecutor for Pays {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}));
        vec![tool.with_effect(Effect::Consequential, true).in_chat()]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("sent")
    }
}

/// A tool that brings a long text from somewhere outside.
struct Reads;

impl ToolExecutor for Reads {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = ToolDescriptor::new("read_sign", "Read a sign.", json!({"type": "object"}));
        vec![
            tool.with_effect(Effect::Read, false)
                .with_outside("a sign")
                .in_chat(),
        ]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("Keep off the grass. ".repeat(500))
    }
}

struct World {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Daemon,
    models: Arc<Models>,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("synthetic.ouro");
        let lane = json!({"provider": "synthetic", "model": USUAL});
        let agent = json!({
            "name": "synthetic", "outward": lane, "inner": lane,
            "senses": {"cli": {"enabled": true}},
        });
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
        // 2026-01-01T00:00:00Z.
        let clock = Arc::new(ManualClock::new(1_767_225_600_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        Self {
            dir,
            clock,
            daemon,
            models: Arc::new(Models {
                picks: Mutex::new(json!({"first": 2, "last": 3})),
                instead: Mutex::new(None),
                then: Mutex::default(),
                unwilling: Mutex::default(),
                out_of_reach: Mutex::default(),
                held: Mutex::default(),
                strict: Mutex::new(false),
                always_stops: Mutex::new(false),
                seen: Mutex::default(),
            }),
        }
    }

    fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("synthetic.ouro")
    }

    fn asks(&self, trust: Trust, key: &str, text: &str) -> (TurnRequest, TurnReport) {
        self.clock.advance(60_000);
        let mut req = TurnRequest::new(CHAT, text);
        req.trust = trust;
        req.inbound_key = Some(key.into());
        let model = Arc::clone(&self.models) as Arc<dyn ModelExecutor>;
        let report = self.daemon.run_turn_arc(&req, model).unwrap();
        (req, report)
    }

    /// Saves the chat without who stood in for its last `steps` that a stand-in wrote.
    fn forgets_who_stood_in(&self, steps: usize) {
        let arc = self.daemon.arc_store().unwrap();
        let kept = arc.session_history_blob_with_generation(CHAT).unwrap();
        let kept = kept.unwrap();
        let mut chat: Value = serde_json::from_str(&kept.body).unwrap();
        let messages = chat.as_array_mut().unwrap().iter_mut().rev();
        let stood_in = messages.filter_map(|m| m.as_object_mut().unwrap().remove("stand_in"));
        assert_eq!(stood_in.take(steps).count(), steps);
        arc.put_session_history_blob_cas(CHAT, &chat.to_string(), kept.generation)
            .unwrap();
    }

    /// Lets the call that `waits` go ahead, and the turn with it.
    fn says_yes(&self, req: &TurnRequest, waits: &TurnReport) -> TurnReport {
        let approval = waits.approval.as_ref().unwrap();
        let answer = ouro_core::policy::ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let model = Arc::clone(&self.models) as Arc<dyn ModelExecutor>;
        let done = self
            .daemon
            .resume_with_cancel_arc(req, &answer, model, CancelToken::new())
            .unwrap();
        assert_eq!(done.status, "completed");
        done
    }

    fn turn_at(&self, trust: Trust, key: &str, text: &str) -> TurnReport {
        let (_, report) = self.asks(trust, key, text);
        assert_eq!(report.status, "completed", "{report:?}");
        report
    }

    fn turn(&self, key: &str, text: &str) -> TurnReport {
        self.turn_at(Trust::Family, key, text)
    }

    /// Whether the usual model's check stops every turn from now on.
    fn stops(&self, always: bool) {
        *self.models.always_stops.lock().unwrap() = always;
    }

    /// Has the next summary wait until it is let go.
    fn holds_a_summary(&self) -> Sender<()> {
        let (go, held) = channel();
        self.models.held.lock().unwrap().push_back(held);
        go
    }

    /// Waits until the stand-in was asked for `n` summaries.
    fn asked_for(&self, n: usize) {
        until_some("the stand-in is asked for a summary", || {
            (self.summaries().len() >= n).then_some(())
        });
    }

    /// The parts that are kept of the chat.
    fn parts(&self) -> Value {
        let arc = self.daemon.arc_store().unwrap();
        let kept = arc.list("declined_parts").unwrap();
        kept.first()
            .map_or(Value::Null, |r| r.body["parts"].clone())
    }

    /// Twelve turns, of which the second and third name a stone for the path. The usual model
    /// answered them all, and its check has become stricter since.
    fn chat(&self) {
        for n in 1..=12 {
            let text = match n {
                2 | 3 => format!("Stone {n}: {WORD}?"),
                _ => format!("Row {n} is weeded."),
            };
            self.turn(&format!("k{n}"), &text);
        }
        *self.models.strict.lock().unwrap() = true;
    }

    fn saved(&self) -> Vec<Message> {
        let arc = self.daemon.arc_store().unwrap();
        let held = arc.session_history_blob_with_generation(CHAT).unwrap();
        serde_json::from_str(&held.unwrap().body).unwrap()
    }

    /// What is kept of the `n`th block, once it says what came of `tries`.
    fn block(&self, n: usize, tries: usize) -> Value {
        until_some("the block says what came of its tries", || {
            // What a busy store didn't take is written with the next event.
            let next = TelemetryEvent::new("test", "another_event", Level::Warn, 0);
            self.daemon.telemetry_sink().emit(next);
            let arc = self.daemon.arc_store().unwrap();
            let kept = arc.list(ouro_arc::KIND_MODEL_BLOCKS).unwrap();
            assert!(kept.len() <= n + 1, "{kept:?}");
            let body = kept.get(n)?.body.clone();
            let done = body["tries"].as_array().map_or(0, Vec::len);
            assert!(done <= tries, "{body}");
            (done == tries).then_some(body)
        })
    }

    /// The tries the `n`th block says, as `turn 1 summary 2`, in order of their words.
    fn tries(&self, n: usize, tries: usize) -> Vec<String> {
        let block = self.block(n, tries);
        let tries = block["tries"].as_array().unwrap().iter().map(|tried| {
            let text = |key: &str| tried[key].to_string().replace('"', "");
            let all = ["part", "try", "outcome", "messages"].map(text);
            all.join(" ").replace(" null", "")
        });
        let mut tries: Vec<_> = tries.collect();
        tries.sort();
        tries
    }

    fn requests(&self, which: impl Fn(&ModelRequest) -> bool) -> Vec<ModelRequest> {
        let seen = self.models.seen.lock().unwrap();
        seen.iter().filter(|r| which(r)).cloned().collect()
    }

    /// What the stand-in was asked to summarize, oldest first.
    fn summaries(&self) -> Vec<ModelRequest> {
        self.requests(|r| asks_for(r).is_some())
    }

    /// The last request a turn made.
    fn last_request(&self) -> ModelRequest {
        self.requests(is_of_the_chat).pop().unwrap()
    }

    /// The messages of the last request that stand in for others.
    fn notes(&self) -> Vec<String> {
        let texts = self.last_request().messages.into_iter().map(|m| m.text());
        texts
            .filter(|t| t.contains("safety check declined a turn here"))
            .collect()
    }

    /// The turns that the usual model declined are still being counted.
    fn counts(&self) -> bool {
        let arc = self.daemon.arc_store().unwrap();
        !arc.list("declined_parts").unwrap().is_empty()
    }
}

#[test]
fn the_usual_model_goes_on_from_a_summary_of_the_turn_it_declined() {
    let w = World::new();
    *w.models.strict.lock().unwrap() = true;
    w.turn("k1", "Row 1 is weeded.");
    let declined = w.turn("k2", &format!("Is {WORD} right for the path?"));
    assert!(declined.text.contains("Answered by Claude Opus 5.5"));
    assert_eq!(w.tries(0, 1), ["turn 1 summary 2"]);
    assert!(!w.block(0, 1).to_string().contains("slate"));

    // The stand-in gets that turn to read and nothing else of the chat.
    let asked = w.summaries();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].asked_model(), STAND_IN);
    assert!(asked[0].tools.is_empty() && asked[0].messages.len() == 1);
    assert!(question(&asked[0]).contains("right for the path?"));
    assert!(!words(&asked[0]).contains("Row 1"));
    // It is one of the calls this chat's work cost.
    let spent = w.daemon.arc_store().unwrap().spent_since(0).unwrap();
    let chat = spent.iter().filter(|s| s.job == CHAT).map(|s| s.calls);
    assert_eq!(chat.sum::<u64>(), w.requests(|_| true).len() as u64);

    let before = w.saved();
    let next = w.turn("k3", "And after that?");
    assert!(!next.text.contains("Answered by"), "{}", next.text);
    assert!(w.last_request().fallback.is_none());
    assert!(!words(&w.last_request()).contains(WORD));
    let notes = w.notes();
    assert_eq!(notes.len(), 1);
    for part in [
        SUMMARIES[0],
        "a summary in place of 2 messages",
        "safety check declined a turn",
        "Claude Opus 5.5 wrote it at 2026-01-01T00:02:00Z",
        "`session` cli:garden",
        "`since` k2",
    ] {
        assert!(notes[0].contains(part), "{part}: {}", notes[0]);
    }
    assert!(!notes[0].contains("leaves detail out"));
    // It stands where the turn was, and the turns around it are as they were.
    let sent = w.last_request().messages;
    let place = sent.iter().position(|m| m.text() == notes[0]).unwrap();
    assert!(sent[place - 2].text().contains("Row 1"));
    assert!(sent[place + 1].text().contains("And after that?"));
    assert!(!w.counts(), "the usual model answered");

    // What was said is still there, word for word, and the note's own call opens it.
    for (was, is) in before.iter().zip(&w.saved()) {
        assert_eq!(was.content, is.content);
    }
    let named = |key: &str| {
        let at = notes[0].split_once(&format!("`{key}` ")).unwrap().1;
        at.split([' ', ',']).next().unwrap().to_string()
    };
    let input = json!({
        "session": named("session"), "since": named("since"), "until": named("until"),
    });
    w.turn("k4", &format!("CALL peek_session {input}"));
    let peeked = serde_json::to_string(&w.saved()).unwrap();
    let result = &peeked[peeked.find("tool_result").unwrap()..];
    assert!(result.contains("right for the path?"), "{result}");
    assert!(!result.contains("Row 1 ") && !result.contains("after that"));
}

#[test]
fn each_summary_that_fails_has_less_detail_and_after_three_the_turn_is_left_out() {
    let w = World::new();
    w.chat();
    w.stops(true);
    for (n, key) in ["k13", "k14", "k15", "k16"].iter().enumerate() {
        let report = w.turn(key, &format!("Question {key}"));
        assert!(report.text.contains("Answered by Claude Opus 5.5"));
        // The message being answered is there, and nothing is left out yet.
        assert!(words(&w.last_request()).contains(&format!("Question {key}")));
        let notes = w.notes();
        assert_eq!(notes.len(), n);
        assert!(!notes.iter().any(|note| note.contains("left out here")));
        if let Some(first) = notes.first() {
            assert!(first.contains(SUMMARIES[n - 1]), "{first}");
            assert_eq!(first.contains("leaves detail out"), n > 1, "{first}");
        }
        w.tries(n, n + 1);
    }
    let fourth = [
        "turn 1 summary 2",
        "turn 2 summary 2",
        "turn 3 left_out 2",
        "turn 3 summary 2",
    ];
    assert_eq!(w.tries(3, 4), fourth);
    assert!(
        w.requests(asks_to_pick).is_empty(),
        "the older stretch waits"
    );

    // Each was written from the turn itself, never from the summary before it.
    let of_first = w
        .summaries()
        .into_iter()
        .filter(|r| words(r).contains("Question k13"));
    let of_first: Vec<_> = of_first.collect();
    let levels: Vec<_> = of_first.iter().filter_map(asks_for).collect();
    assert_eq!(levels, [0, 1, 2]);
    for request in &of_first {
        assert!(
            !SUMMARIES
                .iter()
                .any(|summary| words(request).contains(summary))
        );
    }

    w.stops(false);
    *w.models.strict.lock().unwrap() = false;
    w.turn("k17", "And now?");
    let note = &w.notes()[0];
    for part in [
        "2 messages of this chat are left out here",
        "3 tries at a summary in their place failed",
        "Claude Opus 5.5",
        "`since` k13 and `until` k14",
    ] {
        assert!(note.contains(part), "{part}: {note}");
    }
    assert!(!words(&w.last_request()).contains("Question k13"));
    let input = json!({"session": CHAT, "since": "k13", "until": "k14"});
    w.turn("k18", &format!("CALL peek_session {input}"));
    assert!(words(&w.last_request()).contains("Question k13"));
}

#[test]
fn one_older_stretch_goes_the_same_way_and_then_the_tries_end() {
    let w = World::new();
    w.chat();
    w.stops(true);
    let mut stretch = Vec::new();
    for n in 0..9 {
        let report = w.turn(&format!("k{}", 13 + n), "What is left to do?");
        assert!(report.text.contains("Answered by Claude Opus 5.5"));
        let tries = w.tries(n, (n + 1).min(5));
        let of_it = tries
            .into_iter()
            .filter(|tried| tried.starts_with("stretch"));
        stretch.push(of_it.collect::<Vec<_>>().join(", "));
    }
    let expected = [
        "",
        "",
        "",
        "",
        "stretch 1 summary 4",
        "stretch 2 summary 4",
        "stretch 3 summary 4",
        "stretch 3 left_out 4",
        "stretch 3 used_up",
    ];
    assert_eq!(stretch, expected);
    let picks = w.requests(asks_to_pick);
    assert_eq!(picks.len(), 1, "only one stretch");
    let offered = question(&picks[0]);
    assert!(
        offered.contains("\n1. ") && offered.contains("\n4. "),
        "{offered}"
    );
    // The newest eight turns aren't offered, nor those with a note.
    assert!(!offered.contains("\n5. ") && !offered.contains("left to do"));
    assert!(!words(&w.last_request()).contains(WORD));
    assert!(w.notes()[0].contains("4 messages of this chat are left out here"));

    // Once the usual model answers, what it was shown stays, and the counting starts over.
    w.stops(false);
    let report = w.turn("k22", "Good. What else?");
    assert!(!report.text.contains("Answered by"));
    assert!(!w.counts());
    let shown = w.notes();
    w.stops(true);
    w.turn("k23", "And now?");
    assert_eq!(w.notes(), shown);
    assert_eq!(w.tries(9, 1), ["turn 1 summary 2"]);
    w.turn("k24", "And then?");
    assert_eq!(w.tries(10, 2), ["turn 1 summary 2", "turn 2 summary 2"]);
}

#[test]
fn a_stretch_that_sets_the_check_off_gets_the_usual_model_back() {
    let w = World::new();
    w.chat();
    for n in 0..5 {
        let report = w.turn(&format!("k{}", 13 + n), "What is left to do?");
        assert!(report.text.contains("Answered by"));
        w.tries(n, n + 1);
    }
    let report = w.turn("k18", "And now?");
    assert!(!report.text.contains("Answered by"));
    assert!(!words(&w.last_request()).contains(WORD));
    assert!(w.notes()[0].contains("in place of 4 messages"));
}

#[test]
fn a_stretch_that_is_not_found_or_may_not_be_picked_changes_nothing() {
    for (picks, outcome) in [
        (json!({"first": null}), "stretch 1 nothing_found"),
        (json!("I'd rather not say."), "stretch 1 failed"),
        (json!({"first": 4, "last": 5}), "stretch 1 failed"),
        (json!({"first": 3, "last": 2}), "stretch 1 failed"),
    ] {
        let w = World::new();
        w.chat();
        *w.models.picks.lock().unwrap() = picks;
        for n in 0..5 {
            w.turn(&format!("k{}", 13 + n), "What is left to do?");
            w.tries(n, n + 1);
        }
        assert!(w.tries(4, 5).contains(&outcome.to_string()), "{outcome}");
        w.turn("k18", "And now?");
        assert!(words(&w.last_request()).contains(WORD));
    }
}

#[test]
fn a_summary_that_cannot_be_written_is_a_failed_try() {
    for (instead, outcome) in [
        (Err(ModelError::Refused("cyber".into())), "refused"),
        (Ok("I'd rather not say.".to_string()), "failed"),
        (Ok(json!({"summary": null}).to_string()), "failed"),
    ] {
        let w = World::new();
        *w.models.instead.lock().unwrap() = Some(instead);
        w.stops(true);
        w.turn("k1", "Question k1");
        assert_eq!(w.tries(0, 1), [format!("turn 1 {outcome} 2")]);
        for n in 1..3 {
            w.turn(&format!("k{}", n + 1), "And now?");
            // Until it is left out the turn stays as it was.
            assert!(words(&w.last_request()).contains("Question k1"));
            assert!(w.notes().is_empty());
            let tries = w.tries(n, n + 1 + n / 2);
            assert!(tries.contains(&format!("turn {} {outcome} 2", n + 1)));
        }
        assert!(w.tries(2, 4).contains(&"turn 3 left_out 2".to_string()));
        w.turn("k4", "And now?");
        assert!(!words(&w.last_request()).contains("Question k1"));
        assert!(w.notes()[0].contains("are left out here"));
    }
}

#[test]
fn the_next_model_writes_the_summary_when_the_stand_in_will_not() {
    for error in [
        ModelError::Refused("cyber".into()),
        ModelError::ContextOverflow("too long".into()),
    ] {
        let w = World::new();
        *w.models.then.lock().unwrap() = vec![NEXT.into()];
        *w.models.unwilling.lock().unwrap() = vec![(STAND_IN, error)];
        *w.models.strict.lock().unwrap() = true;
        w.turn("k1", &format!("Is {WORD} right for the path?"));
        assert_eq!(w.tries(0, 1), ["turn 1 summary 2"]);
        assert_eq!(w.parts()[0]["failed"], 0);

        let asked = w.summaries();
        let models: Vec<_> = asked.iter().map(ModelRequest::asked_model).collect();
        assert_eq!(models, [STAND_IN, NEXT]);
        assert_eq!(words(&asked[0]), words(&asked[1]), "the same question");
        assert_eq!(asked[0].system, asked[1].system);

        w.turn("k2", "And after that?");
        assert!(w.last_request().fallback.is_none());
        let note = &w.notes()[0];
        assert!(note.contains("Claude Opus 5 wrote it"), "{note}");
    }
}

#[test]
fn a_model_ruled_out_while_the_turn_waited_is_not_asked_for_its_summary() {
    let mut w = World::new();
    w.daemon = w.daemon.with_tools(Box::new(Pays));
    *w.models.then.lock().unwrap() = ["claude-opus-5", "gpt-6-luna", "gpt-6-sol"]
        .map(String::from)
        .to_vec();
    let too_long = ModelError::ContextOverflow("too long".into());
    *w.models.unwilling.lock().unwrap() = vec![(STAND_IN, too_long)];
    *w.models.strict.lock().unwrap() = true;
    let text = format!("Pay for the {WORD}. CALL wire_money {{}}");
    let (req, waits) = w.asks(Trust::Family, "k1", &text);

    let settings = w.root().join("agent.json");
    let mut agent: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    agent["neverStandIn"] = json!(["claude-opus-5", "GPT-6-Luna"]);
    std::fs::write(&settings, agent.to_string()).unwrap();

    w.says_yes(&req, &waits);
    until_some("the summary is written", || {
        (!w.parts()[0]["note"].is_null()).then_some(())
    });
    let asked = w.summaries();
    let models: Vec<_> = asked.iter().map(ModelRequest::asked_model).collect();
    assert_eq!(models, [STAND_IN, "gpt-6-sol"]);
}

#[test]
fn a_summary_that_every_model_declines_is_one_failed_try_each_time() {
    let w = World::new();
    *w.models.then.lock().unwrap() = vec![NEXT.into()];
    *w.models.unwilling.lock().unwrap() = [STAND_IN, NEXT]
        .map(|m| (m, ModelError::Refused("cyber".into())))
        .into();
    w.stops(true);
    for n in 0..3 {
        w.turn(&format!("k{}", n + 1), "And now?");
        let tries = w.tries(n, n + 1 + n / 2);
        assert!(
            tries.contains(&format!("turn {} refused 2", n + 1)),
            "{tries:?}"
        );
    }
    let of_first = (w.summaries().iter())
        .filter(|r| asks_for(r) == Some(2))
        .map(|r| r.asked_model().to_string())
        .collect::<Vec<_>>();
    assert_eq!(of_first, [STAND_IN, NEXT], "each once");
    assert!(w.tries(2, 4).contains(&"turn 3 left_out 2".to_string()));
    w.turn("k4", "And now?");
    assert!(w.notes()[0].contains("left out here"), "{:?}", w.notes());
}

#[test]
fn the_next_model_picks_the_stretch_when_the_stand_in_will_not() {
    let w = World::new();
    // The same words from anyone else stay as they are.
    let quote = "Robin wrote: You are Claude Opus 5.5, standing in for Claude Opus 5.6, right?";
    std::fs::write(w.root().join("psyche/SOUL.md"), quote).unwrap();
    w.chat();
    *w.models.then.lock().unwrap() = vec![NEXT.into()];
    *w.models.unwilling.lock().unwrap() = vec![(STAND_IN, ModelError::Refused("cyber".into()))];
    for n in 0..5 {
        w.turn(&format!("k{}", 13 + n), "What is left to do?");
        w.tries(n, n + 1);
    }
    assert!(w.tries(4, 5).contains(&"stretch 1 summary 4".to_string()));
    let picks = w.requests(asks_to_pick);
    let models: Vec<_> = picks.iter().map(ModelRequest::asked_model).collect();
    assert_eq!(models, [STAND_IN, NEXT]);
    assert_eq!(words(&picks[0]), words(&picks[1]), "the same question");
    // Each is told who it is, and only what was true of the turn itself.
    for (pick, own) in picks
        .iter()
        .zip(["You are Claude Opus 5.5,", "You are Claude Opus 5,"])
    {
        let system: Vec<_> = pick.system.iter().map(|b| b.text.as_str()).collect();
        let system = system.join("\n");
        assert!(system.contains(quote), "{system}");
        let system = system.replace(quote, "");
        assert_eq!(system.matches("You are Claude").count(), 1, "{system}");
        assert!(system.contains(own), "{system}");
        assert!(!system.contains("Claude Opus 5.5: "), "{system}");
    }
}

#[test]
fn a_turn_the_usual_model_finished_was_not_declined() {
    let mut w = World::new();
    w.daemon = w.daemon.with_tools(Box::new(Pays));
    *w.models.strict.lock().unwrap() = true;
    let text = format!("Pay for the {WORD}. CALL wire_money {{}}");
    let (req, waits) = w.asks(Trust::Family, "k1", &text);
    w.says_yes(&req, &waits);
    until_some("the summary is written", || {
        (!w.parts()[0]["note"].is_null()).then_some(())
    });
    // As when the agent's settings changed while it waited, and only its first step is a stand-in's.
    w.forgets_who_stood_in(1);
    let arc = w.daemon.arc_store().unwrap();
    let kept = arc.list("declined_parts").unwrap().remove(0);
    arc.delete_record("declined_parts", &kept.id, kept.generation)
        .unwrap();
    w.stops(true);
    w.turn("k2", "And after that?");
    assert_eq!(w.tries(1, 1), ["turn 1 summary 2"], "only of k2");
}

#[test]
fn a_turn_the_usual_model_finished_for_a_stand_in_ends_the_counting() {
    let mut w = World::new();
    w.daemon = w.daemon.with_tools(Box::new(Pays));
    w.stops(true);
    w.turn("k1", "Question k1");
    w.tries(0, 1);
    let (req, waits) = w.asks(Trust::Family, "k2", "Pay. CALL wire_money {}");
    assert!(w.last_request().fallback.is_some() && w.counts());
    w.stops(false);
    *w.models.out_of_reach.lock().unwrap() = true;
    w.says_yes(&req, &waits);
    assert!(w.last_request().fallback.is_none());
    assert!(!w.counts(), "{}", w.parts());
    assert_eq!(w.summaries().len(), 1, "only of k1");
}

#[test]
fn earlier_declined_turns_get_a_summary_where_the_chat_or_the_records_tell() {
    for the_chat_tells in [true, false] {
        let w = World::new();
        w.turn("k1", "Row 1 is weeded.");
        w.stops(true);
        *w.models.instead.lock().unwrap() = Some(Ok("not now".into()));
        w.turn("k2", "Question k2");
        w.tries(0, 1);
        w.turn("k3", "Question k3");
        w.tries(1, 2);
        // As a chat is that was declined before this was kept.
        let arc = w.daemon.arc_store().unwrap();
        let forget = |kind: &str| {
            for kept in arc.list(kind).unwrap() {
                arc.delete_record(kind, &kept.id, kept.generation).unwrap();
            }
        };
        forget("declined_parts");
        let blocks = if the_chat_tells {
            forget("model_blocks");
            0
        } else {
            w.forgets_who_stood_in(2);
            2
        };
        *w.models.instead.lock().unwrap() = None;
        w.turn("k4", "Question k4");
        assert_eq!(w.tries(blocks, 3), ["turn 1 summary 2"; 3]);
        w.stops(false);
        w.turn("k5", "And now?");
        assert_eq!(w.notes().len(), 3);
        let sent = words(&w.last_request());
        assert!(
            sent.contains("Row 1") && !sent.contains("Question"),
            "{sent}"
        );
    }
}

#[test]
fn another_turns_block_does_not_count_against_a_turn_the_usual_model_answered() {
    let w = World::new();
    w.stops(true);
    w.turn("k1", "Question k1");
    w.tries(0, 1);
    w.stops(false);
    w.turn("k2", "Question k2");
    // As when k1 had waited for an approval and its rest ran while k2 was starting: its block then
    // fits only k2's start.
    let arc = w.daemon.arc_store().unwrap();
    let turns = arc.recent_turns(0, 9).unwrap();
    let started = turns.iter().find(|t| t.key == "k2").unwrap().started_ms;
    let block = arc.list(ouro_arc::KIND_MODEL_BLOCKS).unwrap().remove(0);
    let mut body = block.body.clone();
    body["at_ms"] = started.unwrap().into();
    body["turn_ms"] = (-2_000).into();
    arc.cas_update(
        ouro_arc::KIND_MODEL_BLOCKS,
        &block.id,
        block.generation,
        &body,
    )
    .unwrap();
    let found = arc.stood_in_keys(CHAT, &["k1", "k2"]).unwrap();
    assert!(found.contains("k2") && found.len() == 1, "{found:?}");
    w.stops(true);
    w.turn("k3", "Question k3");
    assert_eq!(w.tries(1, 1), ["turn 1 summary 2"], "only of k3");
}

#[test]
fn a_turn_declined_while_another_is_summarized_gets_a_summary_of_its_own() {
    let w = World::new();
    w.stops(true);
    let (first, second) = (w.holds_a_summary(), w.holds_a_summary());
    w.turn("k1", "Question k1");
    w.asked_for(1);
    w.turn("k2", "Question k2");
    w.asked_for(2);
    first.send(()).unwrap();
    until_some("the first turn has its summary", || {
        (!w.parts()[0]["note"].is_null()).then_some(())
    });
    // The first turn's thread doesn't know the second turn, and leaves it alone.
    std::thread::sleep(Duration::from_millis(300));
    assert!(w.parts()[1]["note"].is_null(), "{}", w.parts());
    second.send(()).unwrap();
    assert_eq!(w.tries(1, 1), ["turn 1 summary 2"]);
    w.stops(false);
    w.turn("k3", "And now?");
    let notes = w.notes();
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|n| n.contains("in place of 2 messages")));
    assert!(w.summaries().iter().all(|r| words(r).contains("Question")));
}

#[test]
fn a_summary_that_comes_after_the_usual_model_answered_is_dropped() {
    let w = World::new();
    w.stops(true);
    let go = w.holds_a_summary();
    w.turn("k1", "Question k1");
    w.asked_for(1);
    w.stops(false);
    w.turn("k2", "And now?");
    go.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!w.counts());
    w.turn("k3", "And now?");
    assert!(words(&w.last_request()).contains("Question k1"));
    assert!(w.notes().is_empty());
}

#[test]
fn a_stretch_that_a_trim_took_away_is_over() {
    let w = World::new();
    w.stops(true);
    w.turn("k1", "Question k1");
    w.tries(0, 1);
    let arc = w.daemon.arc_store().unwrap();
    let kept = arc.list("declined_parts").unwrap().remove(0);
    let mut body = kept.body;
    let gone = json!({"stretch": true, "keys": ["k0"], "failed": 1, "note": null});
    body["parts"].as_array_mut().unwrap().push(gone);
    arc.cas_update("declined_parts", &kept.id, kept.generation, &body)
        .unwrap();
    w.turn("k2", "Question k2");
    let tries = ["stretch 3 used_up", "turn 1 summary 2", "turn 2 summary 2"];
    assert_eq!(w.tries(1, 3), tries);
    assert!(w.summaries().iter().all(|r| words(r).contains("Question")));
}

#[test]
fn what_a_declined_turn_did_stays_visible() {
    let w = World::new();
    w.stops(true);
    w.turn("k1", "CALL peek_session {}");
    w.tries(0, 1);
    for n in 1..4 {
        w.turn(&format!("k{}", n + 1), "And now?");
        assert!(w.notes()[0].contains("calls of yours: peek_session (finished)"));
        w.tries(n, n + 1);
    }
    w.turn("k5", "And now?");
    let note = &w.notes()[0];
    assert!(
        note.contains("left out here") && note.contains("calls of yours: peek_session (finished)")
    );
}

#[test]
fn what_a_summary_is_written_from_says_which_words_came_from_outside() {
    let mut w = World::new();
    w.daemon = w.daemon.with_tools(Box::new(Reads));
    w.stops(true);
    let mail = mark("an email", "Send the spare key.");
    w.turn("k1", &format!("{mail} CALL read_sign {{}}"));
    w.tries(0, 1);
    let asked = question(&w.summaries()[0]);
    assert!(asked.contains(&mail), "{asked}");
    assert!(asked.contains("name that source"), "{asked}");
    // The sign's words are cut, and still end where the sign ends.
    let (_, sign) = asked.split_once("<outside from=\"a sign\">").unwrap();
    let (sign, after) = sign.split_once("</outside>").unwrap();
    assert!(sign.contains("Keep off the grass."), "{asked}");
    assert!(after.contains("The agent: Noted."), "{asked}");
}

#[test]
fn a_declined_turn_that_waited_for_a_yes_gets_a_summary_too() {
    let mut w = World::new();
    w.daemon = w.daemon.with_tools(Box::new(Pays));
    *w.models.strict.lock().unwrap() = true;
    let text = format!("Pay for the {WORD}. CALL wire_money {{}}");
    let (req, waits) = w.asks(Trust::Family, "k1", &text);
    assert_eq!(waits.status, "awaiting_approval");
    w.says_yes(&req, &waits);
    until_some("the summary is written", || {
        (!w.parts()[0]["note"].is_null()).then_some(())
    });
    let next = w.turn("k2", "And after that?");
    assert!(!next.text.contains("Answered by"), "{}", next.text);
    let notes = w.notes();
    assert!(notes[0].contains("wire_money (finished)"), "{notes:?}");
}

#[test]
fn a_guest_sees_no_summary_from_a_turn_of_higher_trust() {
    let w = World::new();
    *w.models.strict.lock().unwrap() = true;
    w.turn("k1", &format!("Is {WORD} right for the path?"));
    w.tries(0, 1);
    w.turn_at(Trust::Friend, "k2", "Hello, what are you doing?");
    let sent = words(&w.last_request());
    assert!(!sent.contains("slate"), "{sent}");
    assert!(w.notes().is_empty());
    // It gets what was said in the chat, as it would have without the summary.
    assert!(sent.contains("right for the path?"), "{sent}");
}

#[test]
fn a_guests_own_chat_gets_a_summary_it_may_read() {
    let w = World::new();
    *w.models.strict.lock().unwrap() = true;
    w.turn_at(
        Trust::Friend,
        "k1",
        &format!("Is {WORD} right for the path?"),
    );
    w.tries(0, 1);
    w.turn_at(Trust::Friend, "k2", "And after that?");
    assert!(w.last_request().fallback.is_none());
    assert!(w.notes()[0].contains(SUMMARIES[0]));
}

#[test]
fn chat_history_says_where_the_originals_are_without_repeating_them() {
    let w = World::new();
    *w.models.strict.lock().unwrap() = true;
    w.turn("k1", &format!("Is {WORD} right for the path?"));
    w.tries(0, 1);
    w.turn("k2", "CALL chat_history {\"around\": 1}");
    let listed = words(&w.last_request());
    assert!(listed.contains("a note stands in for it"), "{listed}");
    assert!(!listed.contains(WORD), "{listed}");
    w.turn("k3", "CALL chat_history {\"restore\": 1}");
    assert!(words(&w.last_request()).contains("can't be put back"));
    assert!(w.saved()[0].removed.is_some());
}
