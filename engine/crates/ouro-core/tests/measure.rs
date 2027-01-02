//! Throwaway for #6529: real seconds, made-up models.
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_core::waiting::{Wait, Waiting};
use ouro_core::{ModelFallback, TriedModel, TurnClock};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ASKED: &str = "you haven't written to them since they wrote";

#[derive(Clone)]
enum Does {
    /// Stopped after that long, with a category.
    Stop(f64, &'static str),
    /// Begins and ends.
    Say(f64, f64),
    /// Calls a tool, and once that is back begins and ends.
    Tool(&'static str, f64, f64, f64),
}
use Does::*;

struct M {
    does: Vec<(&'static str, Does)>,
    from: Instant,
    log: Mutex<Vec<String>>,
}

fn hold(s: f64, t: &CancelToken) -> Result<(), ModelError> {
    let until = Instant::now() + Duration::from_secs_f64(s);
    while Instant::now() < until {
        if t.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

impl ModelExecutor for M {
    fn complete(&self, req: &ModelRequest, t: &CancelToken) -> Result<ModelStream, ModelError> {
        let word = req.messages.last().unwrap().text().contains(ASKED);
        let who = match &req.fallback {
            Some(f) => f.to.clone(),
            None => "usual".into(),
        };
        let at = self.from.elapsed().as_secs_f64();
        let kind = if word { "line" } else { "answer" };
        self.log
            .lock()
            .unwrap()
            .push(format!("{at:.0}s {who} {kind}"));
        t.dispatch_model(&who, None, None);
        let does = self.does.iter().find(|(m, _)| *m == who).unwrap().1.clone();
        let back = req
            .messages
            .last()
            .unwrap()
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let (begin, end, events) = match does {
            Stop(s, category) => {
                hold(s, t)?;
                if category == "general_harms" {
                    return Err(ModelError::Refused(category.into()));
                }
                let me = TriedModel {
                    model: who.clone(),
                    outcome: category.into(),
                    said: None,
                };
                let rest = |from: usize| {
                    self.does[from..]
                        .iter()
                        .map(|(m, _)| m.to_string())
                        .collect::<Vec<_>>()
                };
                let f = match &req.fallback {
                    None => ModelFallback {
                        from: "usual".into(),
                        to: rest(1)[0].clone(),
                        answered: false,
                        tried: vec![me],
                        then: rest(2),
                    },
                    Some(f) if f.tried.is_empty() => ModelFallback {
                        from: "usual".into(),
                        to: String::new(),
                        answered: false,
                        tried: vec![me],
                        then: vec![],
                    },
                    Some(f) => {
                        let mut f = (**f).clone();
                        f.tried.push(me);
                        if f.then.is_empty() {
                            return Err(ModelError::Refused(category.into()));
                        }
                        f.to = f.then.remove(0);
                        f
                    }
                };
                return Err(ModelError::RefusedForNow {
                    category: category.into(),
                    fallback: Box::new(f),
                });
            }
            Say(b, e) => (b, e, None),
            Tool(name, s, _, _) if !back && !word => (s, s, Some(name)),
            Tool(_, s, _, _) if word => (s, s, None),
            Tool(_, _, b, e) => (b, e, None),
        };
        hold(begin, t)?;
        t.heard();
        if let Some(name) = events {
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "c1",
                        name,
                        json!({}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ));
        }
        if word {
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::TextDelta("Checking. [more]".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ));
        }
        let rest = Duration::from_secs_f64(end - begin);
        Ok(Box::new((0..3).map(move |i| {
            Ok(match i {
                0 => ModelEvent::TextDelta("The answer begins. ".into()),
                1 => {
                    std::thread::sleep(rest);
                    ModelEvent::TextDelta("And ends.".into())
                }
                _ => ModelEvent::Stop(StopReason::EndTurn),
            })
        })))
    }
}

struct Tools;
impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let look = ToolDescriptor::new("look", "Look.", json!({"type": "object"}));
        let pay = ToolDescriptor::new("pay", "Pay.", json!({"type": "object"}));
        vec![
            look.with_effect(Effect::Read, false),
            pay.with_effect(Effect::Consequential, true),
        ]
    }
    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("seen")
    }
}

fn measure(name: &str, before: Option<&str>, does: Vec<(&'static str, Does)>) -> String {
    let clock = SystemClock;
    let now = clock.now_ms();
    let mut history = vec![];
    if let Some(who) = before {
        let mut asked = Message::user_text("and the boat?");
        asked.turn_clock = Some(TurnClock {
            shown_ms: now - 60_000,
            friend_id: None,
            approval_id: None,
        });
        let mut said = Message::assistant(vec![ContentBlock::text("At 3.")]);
        said.stand_in = Some(Box::new(ModelFallback {
            from: "usual".into(),
            to: who.into(),
            answered: true,
            ..Default::default()
        }));
        history = vec![asked, said];
    }
    let from = Instant::now();
    let model = M {
        does,
        from,
        log: Mutex::default(),
    };
    let (hooks, policy, approvals) = (
        Hooks::empty(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
    );
    let (redactor, rng, sink, cancel) = (
        SecretRedactor::new(),
        SeqRng::default(),
        MemorySink::default(),
        CancelToken::new(),
    );
    let deps = TurnDeps {
        model: &model,
        tools: &Tools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };
    let mut cfg = TurnConfig::new("b", "teams:c1", "outward", "usual");
    cfg.waiting = Some(Waiting {
        who: Some("Robin".into()),
        wait: Wait::since(now),
        no_word_yet: None,
        sense: "teams".into(),
        conversation_id: "c1".into(),
        thread: None,
        streams: true,
        wrote: false,
        word_within: Some(Duration::from_secs(2)),
        word_late: Some(Duration::from_secs(20)),
    });
    let mut got: Vec<String> = vec![];
    let out = run_turn_streaming(
        &deps,
        &cfg,
        &mut history,
        Message::user_text("When is my train?"),
        &mut |text| {
            let first = text.trim().chars().take(24).collect::<String>();
            got.push(format!("{:.1}s {first:?}", from.elapsed().as_secs_f64()));
        },
    );
    let out = match out {
        Ok(TurnOutcome::Completed { .. }) => "completed".into(),
        Ok(TurnOutcome::AwaitingApproval(_)) => "asks for a yes".into(),
        other => format!("{other:?}").chars().take(90).collect::<String>(),
    };
    format!(
        "MEASURED {name}\n    {out} at {:.1}s\n    person: {}\n    asked: {}",
        from.elapsed().as_secs_f64(),
        got.join(" | "),
        model.log.lock().unwrap().join(", ")
    )
}

#[test]
fn measure_all() {
    type Row = (
        &'static str,
        Option<&'static str>,
        Vec<(&'static str, Does)>,
    );
    let two = || {
        vec![
            ("usual", Stop(5., "cyber")),
            ("first", Stop(9., "cyber")),
            ("second", Say(10., 20.)),
        ]
    };
    let one = |s, d: Does| vec![("usual", Stop(s, "cyber")), ("first", d)];
    let rows: Vec<Row> = vec![
        ("A1 brief, second answered last", Some("second"), two()),
        ("A2 brief, first answered last", Some("first"), two()),
        ("A3 brief, nobody stood in", None, two()),
        (
            "B category kept back",
            Some("first"),
            vec![("usual", Stop(5., "general_harms")), ("first", Say(3., 6.))],
        ),
        (
            "C1 stopped at 5.5, stand-in 7",
            Some("first"),
            one(5.5, Say(7., 9.)),
        ),
        (
            "C2 stopped at 12, stand-in 7",
            Some("first"),
            one(12., Say(7., 9.)),
        ),
        (
            "D1 not stopped, answers at 4",
            Some("first"),
            vec![("usual", Say(4., 8.)), ("first", Say(7., 9.))],
        ),
        (
            "D2 not stopped, answers at 20",
            Some("first"),
            vec![("usual", Say(20., 25.)), ("first", Say(7., 9.))],
        ),
        (
            "E looks something up",
            Some("first"),
            one(5.5, Tool("look", 7., 4., 6.)),
        ),
        (
            "F wants a tool that waits",
            Some("first"),
            one(5.5, Tool("pay", 7., 4., 6.)),
        ),
    ];
    let all: Vec<String> = std::thread::scope(|s| {
        let run: Vec<_> = rows
            .into_iter()
            .map(|(n, b, d)| s.spawn(move || measure(n, b, d)))
            .collect();
        run.into_iter().map(|t| t.join().unwrap()).collect()
    });
    println!("{}", all.join("\n"));
}
