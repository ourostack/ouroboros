#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use ouro_core::message::{Effect, ToolDescriptor};
use ouro_core::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_core::{ManualClock, SeqRng, StopReason, ToolCall, ToolOutcome};
use ouro_providers::{RecordingSleeper, RetryPolicy, RetryingExecutor};
use std::sync::{Condvar, mpsc};
use std::time::Duration;

// The original five-second bound is for progress after a synthetic request starts, not daemon
// preparation. The controller starts inside complete so preparation cannot spend that allowance.
const WATCHDOG: Duration = Duration::from_secs(5);

#[derive(Default)]
struct ChatClock {
    clock: ManualClock,
    seen: Mutex<(u64, u64)>,
    changed: Condvar,
}

impl Clock for ChatClock {
    fn now_ms(&self) -> u64 {
        let now = self.clock.now_ms();
        if std::thread::current().name() == Some("ouro-chat-race") {
            let mut seen = self.seen.lock().unwrap();
            *seen = (now, seen.1 + 1);
            self.changed.notify_all();
        }
        now
    }
}

impl ChatClock {
    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
        let now = self.clock.now_ms();
        self.wait(|seen| seen.0 >= now);
        self.settle();
    }

    // As in the provider tests' TestClock: the race reads the clock before processing a reply.
    // Count only its reads here, not the daemon's preparation, history or telemetry work.
    fn settle(&self) {
        let reads = self.seen.lock().unwrap().1;
        self.wait(|seen| seen.1 >= reads + 3);
    }

    fn wait(&self, enough: impl Fn(&(u64, u64)) -> bool) {
        let seen = self.seen.lock().unwrap();
        let (seen, _) = self
            .changed
            .wait_timeout_while(seen, WATCHDOG, |seen| !enough(seen))
            .unwrap();
        assert!(
            enough(&seen),
            "the chat race did not process the fixture's boundary"
        );
    }
}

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

/// Known from the turn's own chat: a Teams thread or a Telegram topic says no `reply_to`.
#[test]
fn each_step_is_a_message_of_its_own_only_where_the_host_closes_it() {
    let (_dir, daemon) = daemon();
    for sense in ["teams", "telegram", "imessage", "a2a", "mail", "ahp", "cli"] {
        let mut req = TurnRequest::new("thread-without-reply-to", "hello");
        req.transport = Some(sense.into());
        let steps = daemon
            .conversation_turn_config(&req, "synthetic")
            .steps_are_messages;
        assert_eq!(steps, matches!(sense, "teams" | "telegram"), "{sense}");
    }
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
    controller: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Model {
    fn new(
        streams: Vec<mpsc::Receiver<Option<ModelEvent>>>,
        started: mpsc::Sender<ModelRequest>,
    ) -> Self {
        Self {
            streams: Mutex::new(streams),
            started,
            controller: Mutex::default(),
            worker: Mutex::default(),
        }
    }

    fn controlled(self, controller: impl FnOnce() + Send + 'static) -> Arc<Self> {
        *self.controller.lock().unwrap() = Some(Box::new(controller));
        Arc::new(self)
    }

    fn join(&self) {
        self.worker
            .lock()
            .unwrap()
            .take()
            .expect("the scenario never received its first request")
            .join()
            .unwrap();
    }
}

impl ModelExecutor for Model {
    fn complete(
        &self,
        request: &ModelRequest,
        _: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        let mut streams = self.streams.lock().unwrap();
        self.started.send(request.clone()).unwrap();
        if let Some(controller) = self.controller.lock().unwrap().take() {
            *self.worker.lock().unwrap() = Some(std::thread::spawn(controller));
        }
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
        Ok(Box::new(
            std::iter::from_fn(move || stream.recv().ok().flatten().map(Ok)).fuse(),
        ))
    }
}

struct UsageSink {
    ledger: Arc<surface_usage::LedgerSink>,
    discarded: Option<mpsc::Sender<()>>,
    observed: mpsc::Sender<TelemetryEvent>,
}

impl TelemetrySink for UsageSink {
    fn emit(&self, event: TelemetryEvent) {
        let discarded = event.name == "silent_chat_discarded_usage";
        let observed = matches!(
            event.name.as_str(),
            "silent_chat_second_attempt" | "silent_chat_attempt_ended"
        )
        .then(|| event.clone());
        self.ledger.emit(event);
        if discarded && let Some(discarded) = &self.discarded {
            discarded.send(()).unwrap();
        }
        if let Some(observed) = observed {
            let _ = self.observed.send(observed);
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
        let daemon = daemon.with_clock(clock.clone());
        let (finished, outcome) = mpsc::channel::<Result<TurnReport>>();
        let model = Model::new(vec![incoming], started).controlled(move || {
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
            let recovery = requests.recv_timeout(WATCHDOG).unwrap();
            assert!(!recovery.beside_another);
            assert!(requests.try_recv().is_err());
        });
        let provider = RetryingExecutor::new(
            model.clone(),
            RetryPolicy::default(),
            clock,
            Arc::new(SeqRng::default()),
            Arc::new(RecordingSleeper::new()),
            daemon.sink.clone(),
        );
        let mut request = TurnRequest::new("synthetic", "hello");
        request.transport = Some(transport.into());
        request.trust = Trust::Family;
        let _ = finished.send(daemon.run_turn_streaming(&request, &provider, &mut |_| {}));
        model.join();
    }
}

#[test]
fn slow_daemon_preparation_does_not_spend_the_scenario_watchdog() {
    let (_dir, daemon) = daemon();
    let daemon = Arc::new(daemon);
    let lock = daemon.session_lock("teams:synthetic");
    let held = lock.lock().unwrap();
    let (events, incoming) = mpsc::channel();
    let (started, requests) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let model = Model::new(vec![incoming], started).controlled(move || {
        released.recv_timeout(WATCHDOG).unwrap();
        events
            .send(Some(ModelEvent::TextDelta("ready answer".into())))
            .unwrap();
        events
            .send(Some(ModelEvent::Stop(StopReason::EndTurn)))
            .unwrap();
        let _ = events.send(None);
    });
    let (finished, outcome) = mpsc::channel();
    let worker = {
        let daemon = daemon.clone();
        let model = model.clone();
        std::thread::spawn(move || {
            let mut request = TurnRequest::new("teams:synthetic", "hello");
            request.transport = Some("teams".into());
            request.trust = Trust::Family;
            finished
                .send(daemon.run_turn(&request, model.as_ref()))
                .unwrap();
        })
    };
    let before_release = requests.recv_timeout(WATCHDOG);
    assert_eq!(before_release, Err(mpsc::RecvTimeoutError::Timeout));
    assert!(model.worker.lock().unwrap().is_none());
    drop(held);
    requests.recv_timeout(WATCHDOG).unwrap();
    release.send(()).unwrap();
    let report = outcome.recv_timeout(WATCHDOG).unwrap().unwrap();
    worker.join().unwrap();
    model.join();
    assert_eq!(report.status, "completed");
    assert_eq!(report.text, "ready answer");
    assert!(requests.try_recv().is_err());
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
    let clock = Arc::new(ChatClock::default());
    let (events, streams): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let (started, requests) = mpsc::channel();
    let (ran, tools) = mpsc::channel();
    let (discarded, accounted) = mpsc::channel();
    let (observed, decisions) = mpsc::channel::<TelemetryEvent>();
    let daemon = daemon
        .with_clock(clock.clone())
        .with_tools(Box::new(Record(ran)));
    // Opening the store fixes the turn's tools, so it comes after they are set.
    let store = daemon.arc_store().unwrap();
    let (finished, outcome) = mpsc::channel::<Result<TurnReport>>();
    let (delta, words) = mpsc::channel();
    let scenario_clock = clock.clone();
    let model = Model::new(streams, started).controlled(move || {
        let clock = scenario_clock;
        let first = requests.recv_timeout(WATCHDOG).unwrap();
        clock.advance(29_999);
        assert!(requests.try_recv().is_err());
        assert!(matches!(
            decisions.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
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
                panic!("accepted silent chat had no second request after virtual 30000 ms");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("fixture request channel disconnected before its second request");
            }
        };
        assert_eq!(
            decisions.recv_timeout(WATCHDOG).unwrap().name,
            "silent_chat_second_attempt"
        );
        assert!(!first.beside_another && second.beside_another);
        assert_eq!(
            first,
            ModelRequest {
                beside_another: false,
                // Each is told apart, so that only the one that is picked counts as the answer.
                on_backup: first.on_backup.clone(),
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
        let follow_up = requests.recv_timeout(WATCHDOG).unwrap();
        assert!(!follow_up.beside_another);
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
    });
    let provider = RetryingExecutor::new(
        model.clone(),
        RetryPolicy::default(),
        clock,
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        Arc::new(UsageSink {
            ledger: daemon.sink.clone(),
            discarded: Some(discarded),
            observed,
        }),
    );
    let mut request = TurnRequest::new("teams:synthetic", "record one note");
    request.transport = Some("teams".into());
    request.trust = Trust::Family;
    let result = daemon.run_turn_streaming(&request, &provider, &mut |text| {
        delta.send(text.to_string()).unwrap();
    });
    let _ = finished.send(result);
    model.join();
    let history = daemon.load_history("teams:synthetic").unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|message| message.text() == "one answer")
            .count(),
        1
    );
    let calls: Vec<_> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } => {
                Some((id.as_str(), name.as_str(), input.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![("winning", "record", json!({"attempt": winner}))]
    );
    assert!(
        !history
            .iter()
            .any(|message| message.text().contains("not another answer"))
    );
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
    let clock = Arc::new(ChatClock::default());
    let (events, streams): (Vec<_>, Vec<_>) = (0..3).map(|_| mpsc::channel()).unzip();
    let (started, requests) = mpsc::channel();
    let daemon = daemon.with_clock(clock.clone());
    let (finished, outcome) = mpsc::channel::<Result<TurnReport>>();
    let (delta, words) = mpsc::channel();
    let (observed, decisions) = mpsc::channel::<TelemetryEvent>();
    let scenario_clock = clock.clone();
    let whole = format!("{so_far}{rest}");
    let rest = rest.to_string();
    let so_far = so_far.to_string();
    let model = Model::new(streams, started).controlled(move || {
        let clock = scenario_clock;
        let send = |id: usize, event| {
            // The turn can close its stream as soon as Stop arrives.
            let _ = events[id].send(event);
        };
        requests.recv_timeout(WATCHDOG).unwrap();
        if !so_far.is_empty() {
            send(0, Some(ModelEvent::TextDelta(so_far.clone())));
        }
        send(0, Some(ModelEvent::Stop(stop)));
        send(0, None);
        requests.recv_timeout(WATCHDOG).unwrap();
        if so_far.is_empty() {
            let initial = decisions.recv_timeout(WATCHDOG).unwrap();
            assert_eq!(initial.name, "silent_chat_attempt_ended");
            assert_eq!(initial.attrs["attempt"], json!(1));
        }
        clock.advance(30_000);
        requests.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(
            decisions.recv_timeout(WATCHDOG).unwrap().name,
            "silent_chat_second_attempt"
        );
        send(1, Some(ModelEvent::Stop(StopReason::EndTurn)));
        send(1, None);
        let ended = decisions.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(ended.name, "silent_chat_attempt_ended");
        assert_eq!(ended.attrs["attempt"], json!(1));
        clock.settle();
        assert!(
            matches!(outcome.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "the turn ended while its second attempt was still at work"
        );
        clock.advance(40_000);
        assert!(
            matches!(outcome.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "the turn failed while its second attempt could still answer"
        );
        send(2, Some(ModelEvent::TextDelta(rest.clone())));
        send(2, Some(ModelEvent::Stop(StopReason::EndTurn)));
        send(2, None);
        let report = outcome.recv_timeout(WATCHDOG).unwrap().unwrap();
        assert_eq!(report.status, "completed");
        let whole = format!("{so_far}{rest}");
        assert_eq!(report.text, whole);
        assert_eq!(words.try_iter().collect::<String>(), whole);
        assert!(requests.try_recv().is_err(), "no further request may start");
    });
    let provider = RetryingExecutor::new(
        model.clone(),
        RetryPolicy::default(),
        clock,
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        Arc::new(UsageSink {
            ledger: daemon.sink.clone(),
            discarded: None,
            observed,
        }),
    );
    let mut request = TurnRequest::new("teams:synthetic", "hello");
    request.transport = Some("teams".into());
    request.trust = Trust::Family;
    let result = daemon.run_turn_streaming(&request, &provider, &mut |text| {
        delta.send(text.to_string()).unwrap();
    });
    let _ = finished.send(result);
    model.join();
    let history = daemon.load_history("teams:synthetic").unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(Message::text)
            .collect::<String>(),
        whole
    );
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
