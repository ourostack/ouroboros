#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use ouro_core::message::{Effect, ToolDescriptor};
use ouro_core::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_core::{ManualClock, SeqRng, StopReason, ToolCall, ToolOutcome};
use ouro_providers::{RecordingSleeper, RetryPolicy, RetryingExecutor};
use std::sync::mpsc;
use std::time::Duration;

/// Longer than any check here should take; a wait this long means the test is broken. 60 s, as in
/// `tests/restart_resumes_turns.rs`: 5 s ran out on a busy Windows runner on 31 December 2026 before
/// the turn had made its first request.
const WATCHDOG: Duration = Duration::from_secs(60);

fn daemon() -> (tempfile::TempDir, Daemon) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("psyche")).unwrap();
    std::fs::write(
        dir.path().join("agent.json"),
        r#"{
        "name":"synthetic",
        "outward":{"provider":"synthetic","model":"synthetic-1"},
        "inner":{"provider":"synthetic","model":"synthetic-1"}
    }"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("psyche").join("SOUL.md"), "Answer once.").unwrap();
    let daemon = Daemon::open(dir.path()).unwrap();
    (dir, daemon)
}

#[test]
fn only_message_sense_conversations_opt_in_not_calls_local_turns_or_jobs() {
    let (_dir, daemon) = daemon();
    for sense in [
        "imessage", "teams", "telegram", "mail", "a2a", "voice", "cli", "mcp", "local",
    ] {
        let mut req = TurnRequest::new("thread-without-reply-to", "hello");
        req.transport = Some(sense.into());
        let expected = matches!(sense, "imessage" | "teams" | "telegram" | "mail" | "a2a");
        assert_eq!(
            daemon
                .conversation_turn_config(&req, "synthetic")
                .hedge_silent_model,
            expected,
            "{sense}"
        );
        assert!(
            !daemon
                .lane_turn_config(&req, "synthetic")
                .hedge_silent_model
        );
        assert!(
            !daemon
                .subagent_turn_config(
                    &req,
                    &daemon.conversation_turn_config(&req, "synthetic"),
                    ""
                )
                .hedge_silent_model
        );
    }
    let req = TurnRequest::new("teams:job", "hello");
    assert!(
        !daemon
            .conversation_turn_config(&req, "synthetic")
            .hedge_silent_model
    );
}

struct Model {
    streams: Mutex<Vec<mpsc::Receiver<Option<ModelEvent>>>>,
    started: mpsc::Sender<ModelRequest>,
}

impl ModelExecutor for Model {
    fn complete(
        &self,
        request: &ModelRequest,
        _: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        let mut streams = self.streams.lock().unwrap();
        if streams.is_empty() {
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::TextDelta("one answer".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ));
        }
        let stream = streams.remove(0);
        self.started.send(request.clone()).unwrap();
        Ok(Box::new(
            std::iter::from_fn(move || stream.recv().unwrap().map(Ok)).fuse(),
        ))
    }
}

struct UsageSink {
    ledger: Arc<surface_usage::LedgerSink>,
    discarded: mpsc::Sender<()>,
}

impl TelemetrySink for UsageSink {
    fn emit(&self, event: TelemetryEvent) {
        let discarded = event.name == "silent_chat_discarded_usage";
        self.ledger.emit(event);
        if discarded {
            self.discarded.send(()).unwrap();
        }
    }
}

struct Record(mpsc::Sender<Value>);

impl ToolExecutor for Record {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "record",
                "Record the requested note",
                json!({"type":"object"}),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.0.send(call.input.clone()).unwrap();
        ToolOutcome::ok("recorded")
    }
}

#[test]
fn an_unhedged_empty_chat_keeps_the_existing_empty_response_recovery() {
    for (transport, ending) in ["teams", "cli"]
        .into_iter()
        .flat_map(|transport| ["stop", "usage-eof", "empty-eof"].map(|ending| (transport, ending)))
    {
        let (_dir, daemon) = daemon();
        let clock = Arc::new(ManualClock::new(0));
        let (events, incoming) = mpsc::channel();
        let (started, requests) = mpsc::channel();
        let model = RetryingExecutor::new(
            Arc::new(Model {
                streams: Mutex::new(vec![incoming]),
                started,
            }),
            RetryPolicy::default(),
            clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(RecordingSleeper::new()),
            daemon.sink.clone(),
        );
        let daemon = daemon.with_clock(clock);
        let (finished, outcome) = mpsc::channel();
        let transport = transport.to_string();
        let worker = std::thread::spawn(move || {
            let mut request = TurnRequest::new("synthetic", "hello");
            request.transport = Some(transport);
            request.trust = Trust::Family;
            finished
                .send(daemon.run_turn_streaming(&request, &model, &mut |_| {}))
                .unwrap();
        });
        requests.recv_timeout(WATCHDOG).unwrap();
        if ending != "empty-eof" {
            events
                .send(Some(ModelEvent::Usage(ouro_core::Usage {
                    output_tokens: 3,
                    ..Default::default()
                })))
                .unwrap();
        }
        if ending == "stop" {
            events
                .send(Some(ModelEvent::Stop(StopReason::EndTurn)))
                .unwrap();
        }
        // After Stop the turn may close the stream before this end arrives.
        let ended = events.send(None);
        assert!(ended.is_ok() || ending == "stop");
        let report = outcome.recv_timeout(WATCHDOG).unwrap().unwrap();
        assert_eq!(report.status, "completed");
        assert_eq!(report.text, "one answer");
        worker.join().unwrap();
        assert!(requests.try_recv().is_err());
    }
}

#[test]
fn the_original_attempt_runs_one_set_of_tools_without_waiting_for_the_loser() {
    one_set_of_tools_without_waiting_for_the_loser(0);
}

#[test]
fn the_second_attempt_runs_one_set_of_tools_without_waiting_for_the_loser() {
    one_set_of_tools_without_waiting_for_the_loser(1);
}

fn one_set_of_tools_without_waiting_for_the_loser(winner: usize) {
    let (_dir, daemon) = daemon();
    let clock = Arc::new(ManualClock::new(0));
    let (events, streams): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let (started, requests) = mpsc::channel();
    let (ran, tools) = mpsc::channel();
    let (discarded, accounted) = mpsc::channel();
    let model = RetryingExecutor::new(
        Arc::new(Model {
            streams: Mutex::new(streams),
            started,
        }),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        Arc::new(UsageSink {
            ledger: daemon.sink.clone(),
            discarded,
        }),
    );
    let daemon = daemon
        .with_clock(clock.clone())
        .with_tools(Box::new(Record(ran)));
    // Opening the store fixes the turn's tools, so it comes after they are set.
    let store = daemon.arc_store().unwrap();
    let (finished, outcome) = mpsc::channel();
    let (delta, words) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut request = TurnRequest::new("teams:synthetic", "record one note");
        request.transport = Some("teams".into());
        request.trust = Trust::Family;
        let result = daemon.run_turn_streaming(&request, &model, &mut |text| {
            delta.send(text.to_string()).unwrap();
        });
        finished.send(result).unwrap();
    });
    let first = requests.recv_timeout(WATCHDOG).unwrap();
    clock.advance(29_999);
    assert!(requests.try_recv().is_err());
    clock.advance(1);
    let second = match requests.recv_timeout(WATCHDOG) {
        Ok(second) => second,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            for event in [
                ModelEvent::TextDelta("initial request released for cleanup".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ] {
                events[0].send(Some(event)).unwrap();
            }
            events[0].send(None).unwrap();
            outcome
                .recv_timeout(WATCHDOG)
                .expect("fixture did not finish after releasing its initial request")
                .unwrap();
            worker.join().unwrap();
            panic!("accepted silent chat had no second request after virtual 30000 ms");
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("fixture request channel disconnected before its second request");
        }
    };
    assert!(!first.beside_another && second.beside_another);
    assert_eq!(
        first,
        ModelRequest {
            beside_another: false,
            ..second
        }
    );
    let send = |id: usize, event| events[id].send(Some(event)).unwrap();
    send(
        winner,
        ModelEvent::Block(ContentBlock::tool_use(
            "winning",
            "record",
            json!({"attempt": winner}),
        )),
    );
    send(
        winner,
        ModelEvent::Usage(ouro_core::Usage {
            output_tokens: 5,
            ..Default::default()
        }),
    );
    send(winner, ModelEvent::Stop(StopReason::ToolUse));
    // The turn can close its stream as soon as Stop arrives.
    let _ = events[winner].send(None);
    assert_eq!(
        tools.recv_timeout(WATCHDOG).unwrap(),
        json!({"attempt": winner})
    );
    // The real trimming and media wrappers, history store and turn loop have all run.
    let report = outcome.recv_timeout(WATCHDOG).unwrap().unwrap();
    assert_eq!(report.status, "completed");
    assert_eq!(report.text, "one answer");
    assert_eq!(report.output_tokens, 5);
    assert!(store.counters_with_prefix("model-use:").unwrap().is_empty());
    let loser = 1 - winner;
    send(loser, ModelEvent::TextDelta("not another answer".into()));
    send(
        loser,
        ModelEvent::Block(ContentBlock::tool_use(
            "losing",
            "record",
            json!({"attempt": loser}),
        )),
    );
    send(
        loser,
        ModelEvent::Usage(ouro_core::Usage {
            output_tokens: 9,
            ..Default::default()
        }),
    );
    send(loser, ModelEvent::Stop(StopReason::ToolUse));
    let _ = events[loser].send(None);
    worker.join().unwrap();
    accounted
        .recv_timeout(WATCHDOG)
        .expect("loser usage did not reach the ledger after the winning turn ended");
    let counters = store.counters_with_prefix("model-use:").unwrap();
    assert_eq!(
        counters
            .iter()
            .find(|(key, _)| key.ends_with(":discarded_output_tokens"))
            .map(|(_, count)| *count),
        Some(9)
    );
    assert_eq!(report.output_tokens, 5);
    assert!(tools.try_recv().is_err(), "losing tool must never run");
    assert!(requests.try_recv().is_err(), "no third request may start");
    let said: String = words.try_iter().collect();
    assert_eq!(said, "one answer");
}

/// The turn asks again after one blank answer, so a second one would fail it.
#[test]
fn a_blank_first_attempt_leaves_the_turn_to_the_second_one() {
    the_second_attempt_gives("the answer", "", StopReason::EndTurn);
}

/// Otherwise the reply would stay cut off.
#[test]
fn a_blank_first_attempt_leaves_the_rest_of_a_cut_off_reply_to_the_second_one() {
    the_second_attempt_gives(" and the rest", "The start", StopReason::MaxTokens);
}

/// After a step that said `so_far`, asks twice for the next one, whose first attempt is blank.
fn the_second_attempt_gives(rest: &str, so_far: &str, stop: StopReason) {
    let (_dir, daemon) = daemon();
    let clock = Arc::new(ManualClock::new(0));
    let (events, streams): (Vec<_>, Vec<_>) = (0..3).map(|_| mpsc::channel()).unzip();
    let (started, requests) = mpsc::channel();
    let model = RetryingExecutor::new(
        Arc::new(Model {
            streams: Mutex::new(streams),
            started,
        }),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        daemon.sink.clone(),
    );
    let daemon = daemon.with_clock(clock.clone());
    let (finished, outcome) = mpsc::channel();
    let (delta, words) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut request = TurnRequest::new("teams:synthetic", "hello");
        request.transport = Some("teams".into());
        request.trust = Trust::Family;
        let result = daemon.run_turn_streaming(&request, &model, &mut |text| {
            delta.send(text.to_string()).unwrap();
        });
        finished.send(result).unwrap();
    });
    let send = |id: usize, event| {
        // The turn can close its stream as soon as Stop arrives.
        let _ = events[id].send(event);
    };
    requests.recv_timeout(WATCHDOG).unwrap();
    if !so_far.is_empty() {
        send(0, Some(ModelEvent::TextDelta(so_far.into())));
    }
    send(0, Some(ModelEvent::Stop(stop)));
    send(0, None);
    requests.recv_timeout(WATCHDOG).unwrap();
    clock.advance(30_000);
    requests.recv_timeout(WATCHDOG).unwrap();
    send(1, Some(ModelEvent::Stop(StopReason::EndTurn)));
    send(1, None);
    assert!(
        outcome.recv_timeout(Duration::from_millis(200)).is_err(),
        "the turn ended while its second attempt was still at work"
    );
    clock.advance(40_000);
    assert!(
        outcome.recv_timeout(Duration::from_millis(200)).is_err(),
        "the turn failed while its second attempt could still answer"
    );
    send(2, Some(ModelEvent::TextDelta(rest.into())));
    send(2, Some(ModelEvent::Stop(StopReason::EndTurn)));
    send(2, None);
    let report = outcome.recv_timeout(WATCHDOG).unwrap().unwrap();
    worker.join().unwrap();
    assert_eq!(report.status, "completed");
    let whole = format!("{so_far}{rest}");
    assert_eq!(report.text, whole);
    assert_eq!(words.try_iter().collect::<String>(), whole);
    assert!(requests.try_recv().is_err(), "no further request may start");
}

/// Asks for approval first, and answers once that is given.
struct AsksFirst(Mutex<Vec<Option<String>>>);

impl ModelExecutor for AsksFirst {
    fn complete(
        &self,
        request: &ModelRequest,
        _: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        let mut asked = self.0.lock().unwrap();
        asked.push(request.silent_chat.clone());
        let events = if asked.len() == 1 {
            vec![
                ModelEvent::Block(ContentBlock::tool_use("one", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("booked".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

struct Book;

impl ToolExecutor for Book {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("book", "Book the table", json!({"type":"object"}))
                .with_effect(Effect::Consequential, true)
                .in_chat(),
        ]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("booked")
    }
}

#[test]
fn a_chat_that_goes_on_after_a_yes_is_still_asked_twice() {
    for (session, sense, twice) in [
        ("teams:synthetic", "teams", true),
        ("mail:synthetic", "mail", true),
        ("a2a:synthetic", "a2a", true),
        ("synthetic", "cli", false),
        ("mcp:synthetic", "mcp", false),
        ("habit:synthetic", "cli", false),
        ("scheduled:synthetic", "cli", false),
    ] {
        for said_in_chat in [true, false] {
            let (_dir, daemon) = daemon();
            let daemon = daemon.with_tools(Box::new(Book));
            let model = AsksFirst(Mutex::default());
            let mut request = TurnRequest::new(session, "book a table");
            request.transport = Some(sense.into());
            request.trust = Trust::Family;
            let approval = daemon.run_turn(&request, &model).unwrap().approval.unwrap();
            let answer = ApprovalAnswer {
                checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
                digest: approval["digest"].as_str().unwrap().into(),
                approved: true,
                actor_trust: Trust::Family,
            };
            let report = if said_in_chat {
                daemon.resume(&request, &answer, &model)
            } else {
                daemon.decide_approval(&answer, None, LaneName::Outward, &model)
            };
            assert_eq!(report.unwrap().text, "booked");
            let asked = model.0.into_inner().unwrap();
            let expected = twice.then(|| session.to_string());
            assert_eq!(
                asked,
                [expected.clone(), expected],
                "{session} {said_in_chat}"
            );
        }
    }
}
