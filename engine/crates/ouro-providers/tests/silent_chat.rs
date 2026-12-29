use ouro_core::telemetry::{MemorySink, TelemetryEvent, TelemetrySink};
use ouro_core::*;
use ouro_providers::{RecordingSleeper, RetryPolicy, RetryingExecutor};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

const WATCHDOG: Duration = Duration::from_secs(5);

type EventMessage = Option<Result<ModelEvent, ModelError>>;

#[derive(Default)]
struct TestClock {
    now: AtomicU64,
    seen: Mutex<u64>,
    changed: Condvar,
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        let now = self.now.load(Ordering::SeqCst);
        *self.seen.lock().unwrap() = now;
        self.changed.notify_all();
        now
    }
}

impl TestClock {
    fn set(&self, now: u64) {
        self.now.store(now, Ordering::SeqCst);
        let seen = self.seen.lock().unwrap();
        let (_guard, wait) = self
            .changed
            .wait_timeout_while(seen, WATCHDOG, |seen| *seen < now)
            .unwrap();
        assert!(
            !wait.timed_out(),
            "request coordinator did not observe virtual time"
        );
    }
}

struct Sink {
    memory: MemorySink,
    discarded: mpsc::Sender<TelemetryEvent>,
}

impl TelemetrySink for Sink {
    fn emit(&self, event: TelemetryEvent) {
        if event.name == "silent_chat_discarded_usage" {
            self.discarded.send(event.clone()).unwrap();
        }
        self.memory.emit(event);
    }
}

struct Controlled {
    incoming: Mutex<Vec<mpsc::Receiver<EventMessage>>>,
    started: mpsc::Sender<(ModelRequest, CancelToken)>,
    header: Mutex<Option<mpsc::Receiver<()>>>,
}

impl ModelExecutor for Controlled {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let incoming = self.incoming.lock().unwrap().remove(0);
        let header = self.header.lock().unwrap().take();
        self.started
            .send((request.clone(), cancel.clone()))
            .unwrap();
        if let Some(header) = header {
            header.recv_timeout(WATCHDOG).unwrap();
        }
        Ok(Box::new(std::iter::from_fn(move || {
            incoming.recv_timeout(WATCHDOG).unwrap()
        })))
    }
}

struct Rig {
    executor: RetryingExecutor,
    clock: Arc<TestClock>,
    sink: Arc<Sink>,
    started: mpsc::Receiver<(ModelRequest, CancelToken)>,
    discarded: mpsc::Receiver<TelemetryEvent>,
    events: Vec<mpsc::Sender<EventMessage>>,
    cancel: CancelToken,
}

impl Rig {
    fn new(header: Option<mpsc::Receiver<()>>) -> Self {
        let (started, received) = mpsc::channel();
        let (discarded, usage) = mpsc::channel();
        let (events, incoming) = (0..2).map(|_| mpsc::channel()).unzip();
        let model = Controlled {
            incoming: Mutex::new(incoming),
            started,
            header: Mutex::new(header),
        };
        let clock = Arc::new(TestClock::default());
        let sink = Arc::new(Sink {
            memory: MemorySink::default(),
            discarded,
        });
        let executor = RetryingExecutor::new(
            Arc::new(model),
            RetryPolicy::default(),
            clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(RecordingSleeper::new()),
            sink.clone(),
        );
        Self {
            executor,
            clock,
            sink,
            started: received,
            discarded: usage,
            events,
            cancel: CancelToken::new(),
        }
    }

    fn stream(&self, chat: bool) -> ModelStream {
        let mut request =
            ModelRequest::new("outward", "synthetic", vec![Message::user_text("hello")]);
        request.silent_chat = chat.then(|| "synthetic-chat".into());
        self.executor.complete(&request, &self.cancel).unwrap()
    }

    fn start(&self) -> (ModelRequest, CancelToken) {
        self.started.recv_timeout(WATCHDOG).unwrap()
    }

    fn send(&self, id: usize, event: ModelEvent) {
        self.events[id - 1].send(Some(Ok(event))).unwrap();
    }

    fn end(&self, id: usize) {
        self.send(id, ModelEvent::Stop(StopReason::EndTurn));
        // The ordinary job executor can close its stream as soon as Stop arrives.
        let _ = self.events[id - 1].send(None);
    }

    fn usage(&self, id: usize) {
        self.send(
            id,
            ModelEvent::Usage(Usage {
                input_tokens: 11,
                output_tokens: 7,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
            }),
        );
    }
}

#[test]
fn a_silent_model_is_asked_again_and_the_first_answer_is_used() {
    for winner in [1, 2] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        let (initial, first_cancel) = rig.start();
        rig.clock.set(29_999);
        assert!(
            rig.started.try_recv().is_err(),
            "asked again before 30 seconds"
        );
        rig.clock.set(30_000);
        let (extra, second_cancel) = rig.start();
        assert_eq!(
            initial, extra,
            "both attempts must receive exactly the same request"
        );
        let consumer = std::thread::spawn(move || collect_response(stream).unwrap());
        rig.send(winner, ModelEvent::TextDelta("one answer".into()));
        rig.usage(winner);
        rig.end(winner);
        // The winner completes without waiting for the blocked loser.
        let response = consumer.join().unwrap();
        assert_eq!(response.text(), "one answer");
        assert_eq!(response.usage.output_tokens, 7);
        let loser = 3 - winner;
        assert!(
            if loser == 1 {
                first_cancel
            } else {
                second_cancel
            }
            .is_cancelled()
        );
        assert!(!rig.cancel.is_cancelled());
        rig.send(loser, ModelEvent::TextDelta("never delivered".into()));
        rig.send(
            loser,
            ModelEvent::Block(ContentBlock::tool_use(
                "loser",
                "write_note",
                serde_json::json!({"text": "never run"}),
            )),
        );
        rig.usage(loser);
        rig.end(loser);
        let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(discarded.attrs["attempt"], loser);
        assert_eq!(discarded.attrs["input_tokens"], 11);
        assert_eq!(discarded.attrs["output_tokens"], 7);
        assert_eq!(discarded.attrs["cache_read_tokens"], 3);
        assert_eq!(discarded.attrs["cache_write_tokens"], 2);
        assert_eq!(discarded.attrs["usage_complete"], true);
        assert!(
            response
                .blocks
                .iter()
                .all(|b| !matches!(b, ContentBlock::ToolUse { .. }))
        );
        assert!(
            rig.started.try_recv().is_err(),
            "there must be no third attempt"
        );
    }
}

#[test]
fn a_cancelled_loser_cannot_keep_the_winning_turn_alive() {
    let rig = Rig::new(None);
    let mut stream = rig.stream(true);
    let (_, initial) = rig.start();
    let initial_open = initial.alive_while(Alive::ModelOpen);
    assert_eq!(rig.cancel.alive_inside(), Alive::ModelOpen);
    rig.clock.set(30_000);
    let (_, extra) = rig.start();
    let extra_open = extra.alive_while(Alive::ModelOpen);
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    drop(extra_open);
    assert_eq!(
        stream.next(),
        Some(Ok(ModelEvent::TextDelta("answer".into())))
    );
    assert!(initial.is_cancelled());
    assert_eq!(rig.cancel.alive_inside(), Alive::Nothing);
    let beats = rig.cancel.beats();
    initial.beat();
    drop(initial_open);
    assert_eq!(rig.cancel.beats(), beats);
    rig.usage(1);
    rig.end(1);
    rig.end(2);
    collect_response(stream).unwrap();
    let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(discarded.attrs["usage_complete"], true);
    assert_eq!(discarded.attrs["output_tokens"], 7);
}

#[test]
fn an_accepted_request_with_no_headers_is_also_asked_again() {
    let (release, header) = mpsc::channel();
    let rig = Rig::new(Some(header));
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("second".into()));
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "second");
    release.send(()).unwrap();
    rig.send(1, ModelEvent::TextDelta("first".into()));
    rig.end(1);
    rig.discarded.recv_timeout(WATCHDOG).unwrap();
}

#[test]
fn progress_disarms_the_second_attempt_even_if_the_reply_then_stays_quiet() {
    for progress in [
        ModelEvent::TextDelta("slow ".into()),
        ModelEvent::ThinkingDelta("working".into()),
        ModelEvent::Block(ContentBlock::tool_use(
            "look",
            "read",
            serde_json::json!({}),
        )),
    ] {
        let rig = Rig::new(None);
        let mut stream = rig.stream(true);
        rig.start();
        rig.send(1, progress.clone());
        assert_eq!(stream.next().unwrap().unwrap(), progress);
        rig.clock.set(300_000);
        assert!(rig.started.try_recv().is_err());
        rig.send(1, ModelEvent::TextDelta("initial answer".into()));
        rig.end(1);
        let response = collect_response(stream).unwrap();
        assert_eq!(response.text(), "initial answer");
        assert!(rig.started.try_recv().is_err());
    }
}

#[test]
fn cancellation_stops_both_attempts_and_reports_incomplete_usage() {
    let rig = Rig::new(None);
    let mut stream = rig.stream(true);
    let (_, initial) = rig.start();
    rig.clock.set(30_000);
    let (_, extra) = rig.start();
    rig.cancel.cancel();
    assert_eq!(stream.next(), Some(Err(ModelError::Cancelled)));
    assert_eq!(stream.next(), None);
    assert!(initial.is_cancelled() && extra.is_cancelled());
    rig.events[0]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    rig.events[1]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    for _ in 0..2 {
        let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(discarded.attrs["usage_complete"], false);
    }
}

#[test]
fn a_failed_attempt_does_not_displace_the_other_and_both_failures_are_explicit() {
    for both in [false, true] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        rig.events[0]
            .send(Some(Err(ModelError::Invalid("initial failed".into()))))
            .unwrap();
        if both {
            rig.events[1]
                .send(Some(Err(ModelError::Invalid("extra failed".into()))))
                .unwrap();
            assert_eq!(
                collect_response(stream),
                Err(ModelError::Invalid("initial failed".into()))
            );
            rig.discarded.recv_timeout(WATCHDOG).unwrap();
            rig.discarded.recv_timeout(WATCHDOG).unwrap();
        } else {
            rig.send(2, ModelEvent::TextDelta("survivor".into()));
            rig.end(2);
            assert_eq!(collect_response(stream).unwrap().text(), "survivor");
            rig.discarded.recv_timeout(WATCHDOG).unwrap();
        }
    }
}

#[test]
fn jobs_keep_the_slow_initial_request_without_a_concurrent_attempt() {
    let rig = Rig::new(None);
    let executor = rig.executor.clone();
    let cancel = rig.cancel.clone();
    let worker = std::thread::spawn(move || {
        let request = ModelRequest::new("outward", "synthetic", vec![]);
        collect_response(executor.complete(&request, &cancel).unwrap()).unwrap()
    });
    rig.start();
    rig.clock.now.store(300_000, Ordering::SeqCst);
    rig.send(1, ModelEvent::TextDelta("slow job".into()));
    rig.end(1);
    assert_eq!(worker.join().unwrap().text(), "slow job");
    assert!(rig.started.try_recv().is_err());
    assert!(
        !rig.sink
            .memory
            .names()
            .iter()
            .any(|n| n.starts_with("silent_chat"))
    );
}

#[test]
fn simultaneous_answers_commit_only_one_stream() {
    for _ in 0..8 {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        let ready = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = rig
            .events
            .iter()
            .enumerate()
            .map(|(id, events)| {
                let events = events.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    ready.wait();
                    for event in [
                        ModelEvent::TextDelta(format!("answer-{id}")),
                        ModelEvent::Usage(Usage {
                            output_tokens: 7,
                            ..Default::default()
                        }),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ] {
                        events.send(Some(Ok(event))).unwrap();
                    }
                    events.send(None).unwrap();
                })
            })
            .collect();
        ready.wait();
        let answer = collect_response(stream).unwrap();
        assert!(matches!(answer.text().as_str(), "answer-0" | "answer-1"));
        assert_eq!(answer.usage.output_tokens, 7);
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["output_tokens"],
            7
        );
        assert!(rig.started.try_recv().is_err());
    }
}

#[test]
fn empty_eof_does_not_cancel_the_other_answer_and_no_usage_is_unknown() {
    for empty in [1, 2] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        rig.events[empty - 1].send(None).unwrap();
        let winner = 3 - empty;
        rig.send(winner, ModelEvent::TextDelta("surviving answer".into()));
        rig.end(winner);
        assert_eq!(collect_response(stream).unwrap().text(), "surviving answer");
        assert_eq!(
            rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["usage_complete"],
            false
        );
    }
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    rig.end(2);
    collect_response(stream).unwrap();
    rig.end(1);
    assert_eq!(
        rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["usage_complete"],
        false
    );
}

#[test]
fn dropping_the_consumer_cancels_both_and_keeps_delayed_usage() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    let (_, first) = rig.start();
    rig.clock.set(30_000);
    let (_, second) = rig.start();
    drop(stream);
    assert!(first.is_cancelled() && second.is_cancelled());
    for id in [1, 2] {
        rig.usage(id);
        rig.end(id);
    }
    for _ in 0..2 {
        let usage = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(usage.attrs["output_tokens"], 7);
    }
}
