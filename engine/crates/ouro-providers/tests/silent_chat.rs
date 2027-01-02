use ouro_core::telemetry::{MemorySink, TelemetryEvent, TelemetrySink, Turn};
use ouro_core::*;
use ouro_providers::{RecordingSleeper, RetryPolicy, RetryingExecutor};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

const WATCHDOG: Duration = Duration::from_secs(5);

type EventMessage = Option<Result<ModelEvent, ModelError>>;

#[derive(Default)]
struct TestClock {
    now: AtomicU64,
    /// The latest time read, and how many times it was.
    seen: Mutex<(u64, u64)>,
    changed: Condvar,
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        let now = self.now.load(Ordering::SeqCst);
        let mut seen = self.seen.lock().unwrap();
        *seen = (now, seen.1 + 1);
        drop(seen);
        self.changed.notify_all();
        now
    }
}

impl TestClock {
    fn set(&self, now: u64) {
        self.now.store(now, Ordering::SeqCst);
        self.wait("did not observe virtual time", |seen| seen.0 >= now);
        self.settle();
    }

    /// Waits until the race has seen all that came before: it reads the clock, then looks.
    fn settle(&self) {
        let reads = self.seen.lock().unwrap().1;
        self.wait("stopped looking", |seen| seen.1 >= reads + 3);
    }

    fn wait(&self, problem: &str, enough: impl Fn(&(u64, u64)) -> bool) {
        let seen = self.seen.lock().unwrap();
        let (_guard, wait) = self
            .changed
            .wait_timeout_while(seen, WATCHDOG, |seen| !enough(seen))
            .unwrap();
        assert!(!wait.timed_out(), "the race {problem}");
    }
}

struct Sink {
    memory: MemorySink,
    discarded: mpsc::Sender<TelemetryEvent>,
}

impl TelemetrySink for Sink {
    fn emit(&self, event: TelemetryEvent) {
        let event = event.in_turn();
        if event.name == "silent_chat_discarded_usage" {
            self.discarded.send(event.clone()).unwrap();
        }
        self.memory.emit(event);
    }
}

/// A request asked on its own thread, because `complete` waits for the first output.
/// Dropped before that, it is given up on.
struct Asked {
    asking: Option<std::thread::JoinHandle<Result<ModelStream, ModelError>>>,
    stream: Option<ModelStream>,
    cancel: CancelToken,
}

fn ask(executor: &RetryingExecutor, request: ModelRequest, cancel: &CancelToken) -> ModelStream {
    let executor = executor.clone();
    let token = cancel.clone();
    let turn = Turn::current();
    Box::new(Asked {
        asking: Some(std::thread::spawn(move || {
            let _turn = Turn::enter(turn);
            token.call_model(&executor, &request, None)
        })),
        stream: None,
        cancel: cancel.clone(),
    })
}

impl Iterator for Asked {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(asking) = self.asking.take() {
            match asking.join().unwrap() {
                Ok(stream) => self.stream = Some(stream),
                Err(error) => return Some(Err(error)),
            }
        }
        self.stream.as_mut()?.next()
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        if self.asking.is_some() {
            self.cancel.cancel();
        }
    }
}

struct Controlled {
    refuse: AtomicBool,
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
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(ModelError::RateLimited {
                retry_after_ms: None,
            });
        }
        let incoming = self.incoming.lock().unwrap().remove(0);
        let header = self.header.lock().unwrap().take();
        self.started
            .send((request.clone(), cancel.clone()))
            .unwrap();
        if let Some(header) = header {
            header.recv_timeout(WATCHDOG).unwrap();
        }
        let cancel = cancel.clone();
        let mut stopped = false;
        Ok(Box::new(std::iter::from_fn(move || {
            let event = incoming.recv_timeout(WATCHDOG).unwrap();
            stopped |= matches!(event, Some(Ok(ModelEvent::Stop(_))));
            // A real response that ends early, or was dropped, counts its own broken-off work.
            if matches!(event, Some(Err(ModelError::Cancelled))) || (event.is_none() && !stopped) {
                cancel.model_broke_off(Usage::default());
            }
            event
        })))
    }
}

struct Rig {
    model: Arc<Controlled>,
    executor: RetryingExecutor,
    clock: Arc<TestClock>,
    sink: Arc<Sink>,
    started: mpsc::Receiver<(ModelRequest, CancelToken)>,
    discarded: mpsc::Receiver<TelemetryEvent>,
    events: Vec<mpsc::Sender<EventMessage>>,
    cancel: CancelToken,
    ends_turn: EndsTurn,
    fallback: Option<ModelFallback>,
}

impl Rig {
    fn new(header: Option<mpsc::Receiver<()>>) -> Self {
        let (started, received) = mpsc::channel();
        let (discarded, usage) = mpsc::channel();
        let (events, incoming) = (0..3).map(|_| mpsc::channel()).unzip();
        let model = Arc::new(Controlled {
            refuse: AtomicBool::new(false),
            incoming: Mutex::new(incoming),
            started,
            header: Mutex::new(header),
        });
        let clock = Arc::new(TestClock::default());
        let sink = Arc::new(Sink {
            memory: MemorySink::default(),
            discarded,
        });
        let executor = RetryingExecutor::new(
            model.clone(),
            RetryPolicy::default(),
            clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(RecordingSleeper::new()),
            sink.clone(),
        );
        Self {
            model,
            executor,
            clock,
            sink,
            started: received,
            discarded: usage,
            events,
            cancel: CancelToken::new(),
            ends_turn: EndsTurn::default(),
            fallback: None,
        }
    }

    /// The same, with refused requests held in their wait.
    fn paused() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let mut rig = Self::new(None);
        let (waits, waiting) = mpsc::channel();
        let (go_on, over) = mpsc::channel();
        rig.executor = RetryingExecutor::new(
            rig.model.clone(),
            RetryPolicy::default(),
            rig.clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(Paused {
                waits,
                over: Mutex::new(over),
            }),
            rig.sink.clone(),
        );
        (rig, waiting, go_on)
    }

    fn stream(&self, chat: bool) -> ModelStream {
        let mut request =
            ModelRequest::new("outward", "synthetic", vec![Message::user_text("hello")]);
        request.silent_chat = chat.then(|| "synthetic-chat".into());
        request.ends_turn = self.ends_turn;
        request.fallback = self.fallback.clone();
        ask(&self.executor, request, &self.cancel)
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
                ..Default::default()
            }),
        );
    }
}

#[test]
fn an_answerless_second_response_cannot_displace_the_firsts_answer() {
    for preface in [
        None,
        Some(ModelEvent::TextDelta(String::new())),
        Some(ModelEvent::TextDelta(" \n".into())),
        Some(ModelEvent::ThinkingDelta("still thinking".into())),
    ] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        if let Some(preface) = preface {
            rig.send(2, preface);
        }
        rig.usage(2);
        rig.end(2);
        rig.clock.settle();
        rig.send(1, ModelEvent::TextDelta("valid answer".into()));
        rig.usage(1);
        rig.end(1);
        let response = collect_response(stream).unwrap();
        assert_eq!(response.text(), "valid answer");
        assert_eq!(response.usage.output_tokens, 7);
        assert_eq!(
            rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["output_tokens"],
            7
        );
        assert!(rig.started.try_recv().is_err());
    }
}

#[test]
fn what_a_request_let_go_for_a_first_word_used_is_recorded() {
    let mut rig = Rig::new(None);
    // Already there when the request goes out, so a slow machine reads it in time too.
    rig.usage(1);
    let turn = CancelToken::new();
    turn.set_turn_id(42);
    let _turn = Turn::enter(Some(Turn {
        id: 42,
        session: "cli:robin".into(),
        began_ms: 0,
    }));
    rig.cancel = turn.first_request();
    let stream = rig.stream(true);
    rig.start();
    // The word was the whole answer.
    rig.cancel.cancel();
    assert_eq!(collect_response(stream).unwrap_err(), ModelError::Cancelled);
    rig.events[0]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(discarded.attrs["output_tokens"], 7);
    assert_eq!(discarded.attrs["usage_complete"], false);
    assert_eq!(discarded.attrs["turn_id"], 42);
    assert_eq!(discarded.attrs["session_id"], "cli:robin");
}

/// The turn may go on with its answer, so what it used isn't known to be wasted before that.
#[test]
fn what_a_request_used_is_recorded_once_it_is_known_whether_its_answer_is() {
    for taken in [false, true] {
        let mut rig = Rig::new(None);
        rig.cancel = CancelToken::new().first_request();
        let stream = rig.stream(true);
        rig.start();
        rig.send(1, ModelEvent::TextDelta("At 4.".into()));
        rig.usage(1);
        rig.end(1);
        collect_response(stream).unwrap();
        assert!(rig.discarded.try_recv().is_err());
        if taken {
            rig.cancel.take();
            rig.cancel.cancel();
            let (_, used) = (drop(rig.executor), rig.discarded);
            assert!(used.recv_timeout(Duration::from_millis(200)).is_err());
        } else {
            rig.cancel.cancel();
            let used = rig.discarded.recv_timeout(WATCHDOG).unwrap();
            assert_eq!(used.attrs["output_tokens"], 7);
        }
    }
}

/// A turn never has three requests out for one step.
#[test]
fn a_silent_request_is_asked_again_only_in_the_place_of_its_word() {
    for begun in [false, true] {
        let mut rig = Rig::new(None);
        let turn = CancelToken::new();
        rig.cancel = turn.first_request();
        let word = turn.word_beside(&rig.cancel);
        assert!(!begun || word.begin());
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        if begun {
            assert!(rig.started.try_recv().is_err());
            word.take();
        }
        rig.start();
        assert!(word.is_cancelled() != begun);
        rig.send(2, ModelEvent::TextDelta("At 4.".into()));
        rig.end(2);
        assert_eq!(collect_response(stream).unwrap().text(), "At 4.");
        rig.end(1);
    }
}

/// The same request, told that it goes out beside another.
fn beside(request: &ModelRequest) -> ModelRequest {
    let mut request = request.clone();
    assert!(!std::mem::replace(&mut request.beside_another, true));
    request
}

#[test]
fn a_silent_request_after_a_transient_refusal_is_also_asked_again() {
    let rig = Rig::new(None);
    rig.model.refuse.store(true, Ordering::SeqCst);
    let stream = rig.stream(true);
    let consumer = std::thread::spawn(move || collect_response(stream).unwrap());
    let (initial, _) = rig.start();
    rig.clock.set(30_000);
    let (extra, _) = rig.start();
    assert_eq!(beside(&initial), extra);
    rig.send(2, ModelEvent::TextDelta("answer after refusal".into()));
    rig.usage(2);
    rig.end(2);
    assert_eq!(consumer.join().unwrap().text(), "answer after refusal");
    rig.usage(1);
    rig.end(1);
    assert_eq!(
        rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["output_tokens"],
        7
    );
    assert!(rig.started.try_recv().is_err());
}

/// Whatever waits for a new sign-in or trims a too long request acts on what `complete` returns.
#[test]
fn a_failure_before_any_output_is_what_the_request_returns() {
    for asked_twice in [false, true] {
        let rig = Rig::new(None);
        let executor = rig.executor.clone();
        let cancel = rig.cancel.clone();
        let worker = std::thread::spawn(move || {
            let mut request = ModelRequest::new("outward", "synthetic", vec![]);
            request.silent_chat = Some("synthetic-chat".into());
            executor.complete(&request, &cancel).map(drop)
        });
        rig.start();
        if asked_twice {
            rig.clock.set(30_000);
            rig.start();
        }
        let refused = ModelError::SignInRefused {
            provider: Some("synthetic".into()),
            why: "HTTP 401".into(),
        };
        for events in rig.events.iter().take(1 + usize::from(asked_twice)) {
            events.send(Some(Err(refused.clone()))).unwrap();
        }
        assert_eq!(worker.join().unwrap(), Err(refused));
    }
}

#[test]
fn a_silent_model_is_asked_again_and_the_first_answer_is_used() {
    for winner in [1, 2] {
        let mut rig = Rig::new(None);
        let attempts = Arc::new(crate::common::Attempts::default());
        rig.cancel = rig.cancel.with_model_calls(attempts.clone());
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
            beside(&initial),
            extra,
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
        let calls = attempts.0.lock().unwrap();
        assert_eq!(calls.len(), 2, "one call per request, none for the race");
        assert_ne!(calls[0].id, calls[1].id);
        assert_eq!(calls[0].usage, Some(response.usage.into()));
        assert_eq!(calls[1].usage, Some(response.usage.into()));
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
    // Long enough for a race that would ask again to have looked at the time.
    std::thread::sleep(Duration::from_millis(100));
    assert!(rig.started.try_recv().is_err());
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
            .take(2)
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
                        // The one that loses may be stopped before it has said everything.
                        let _ = events.send(Some(Ok(event)));
                    }
                    let _ = events.send(None);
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
        let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert!(dropped.attrs["output_tokens"] == 7 || dropped.attrs["usage_complete"] == false);
        assert!(rig.started.try_recv().is_err());
    }
}

#[test]
fn a_second_that_ends_with_nothing_leaves_the_first_alone_and_no_usage_is_unknown() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.events[1].send(None).unwrap();
    rig.clock.settle();
    rig.send(1, ModelEvent::TextDelta("surviving answer".into()));
    rig.end(1);
    assert_eq!(collect_response(stream).unwrap().text(), "surviving answer");
    assert_eq!(
        rig.discarded.recv_timeout(WATCHDOG).unwrap().attrs["usage_complete"],
        false
    );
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
fn a_cancelled_losers_known_partial_usage_is_counted_as_incomplete() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    rig.usage(2);
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "answer");
    rig.usage(1);
    rig.events[0]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(discarded.attrs["input_tokens"], 11);
    assert_eq!(discarded.attrs["output_tokens"], 7);
    assert_eq!(discarded.attrs["cache_read_tokens"], 3);
    assert_eq!(discarded.attrs["cache_write_tokens"], 2);
    assert_eq!(discarded.attrs["usage_complete"], false);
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

fn outage() -> ModelError {
    ModelError::Unavailable("synthetic outage".into())
}

#[test]
fn the_first_requests_final_error_is_returned_at_once_and_the_seconds_is_not() {
    // One the turn mends itself, by asking for less.
    let refused = |who: &str| ModelError::ContextOverflow(format!("{who} refused"));
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    let (_, second) = rig.start();
    rig.events[0].send(Some(Err(refused("first")))).unwrap();
    assert_eq!(collect_response(stream), Err(refused("first")));
    assert!(second.is_cancelled());

    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.events[1].send(Some(Err(refused("second")))).unwrap();
    rig.clock.settle();
    rig.send(1, ModelEvent::TextDelta("the first after all".into()));
    rig.end(1);
    assert_eq!(
        collect_response(stream).unwrap().text(),
        "the first after all"
    );
    assert!(rig.started.try_recv().is_err());
}

/// The second is at work when the first fails for good.
#[test]
fn a_second_still_at_work_can_answer_after_the_first_gave_up() {
    let busy = || ModelError::RateLimited {
        // Longer than a request waits.
        retry_after_ms: Some(600_000),
    };
    let refused = || ModelError::Refused("synthetic".into());
    let endings = [
        "answers",
        "fails",
        "goes silent, then answers",
        "goes silent, then fails",
    ];
    let not_offered = ModelError::UnsupportedModel("synthetic".into());
    for (error, ending) in [busy(), refused(), not_offered]
        .into_iter()
        .flat_map(|error| endings.map(|e| (error.clone(), e)))
    {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        rig.send(2, ModelEvent::ThinkingDelta("hm".into()));
        rig.clock.settle();
        rig.events[0].send(Some(Err(error.clone()))).unwrap();
        rig.clock.settle();
        rig.clock.set(50_000);
        rig.send(2, ModelEvent::ThinkingDelta("nearly".into()));
        rig.clock.settle();
        rig.clock.set(75_000);
        if ending.starts_with("goes silent") {
            rig.clock.set(300_000);
        }
        if ending.ends_with("answers") {
            rig.send(2, ModelEvent::TextDelta("the second".into()));
            rig.end(2);
            assert_eq!(collect_response(stream).unwrap().text(), "the second");
        } else {
            rig.events[1].send(Some(Err(busy()))).unwrap();
            assert_eq!(collect_response(stream), Err(error), "{ending}");
        }
    }
}

/// Holds a refused request in its wait until the test lets it try again.
struct Paused {
    waits: mpsc::Sender<()>,
    over: Mutex<mpsc::Receiver<()>>,
}

impl ouro_providers::Sleeper for Paused {
    fn sleep(&self, _: u64, cancel: &CancelToken) -> bool {
        self.waits.send(()).unwrap();
        self.over.lock().unwrap().recv_timeout(WATCHDOG).unwrap();
        !cancel.is_cancelled()
    }
}

#[test]
fn a_second_that_waits_to_try_again_can_answer_after_the_first_gave_up() {
    let busy = |retry_after_ms| ModelError::RateLimited {
        // Longer than a request waits.
        retry_after_ms: Some(retry_after_ms),
    };
    for first_fails_first in [false, true] {
        for answers in [true, false] {
            let (rig, waiting, go_on) = Rig::paused();
            let stream = rig.stream(true);
            rig.start();
            rig.clock.set(30_000);
            rig.start();
            let give_up = || {
                rig.events[0].send(Some(Err(busy(600_000)))).unwrap();
                rig.clock.settle();
            };
            if first_fails_first {
                give_up();
            }
            rig.events[1].send(Some(Err(outage()))).unwrap();
            waiting.recv_timeout(WATCHDOG).unwrap();
            if !first_fails_first {
                give_up();
            }
            // A wait that a provider asked for isn't silence, however long.
            rig.clock.set(90_000);
            go_on.send(()).unwrap();
            rig.start();
            if answers {
                rig.send(3, ModelEvent::TextDelta("the second".into()));
                rig.end(3);
                assert_eq!(collect_response(stream).unwrap().text(), "the second");
            } else {
                rig.events[2].send(Some(Err(busy(700_000)))).unwrap();
                assert_eq!(collect_response(stream), Err(busy(600_000)));
            }
        }
    }
}

#[test]
fn a_first_request_that_fails_is_retried_while_the_second_stays_silent() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.clock.set(40_000);
    rig.events[0].send(Some(Err(outage()))).unwrap();
    rig.start();
    rig.send(3, ModelEvent::TextDelta("the retry".into()));
    rig.end(3);
    assert_eq!(collect_response(stream).unwrap().text(), "the retry");
}

/// Ends request `id` with thinking and no answer.
fn say_nothing(rig: &Rig, id: usize, ending: &StopReason) {
    rig.send(id, ModelEvent::ThinkingDelta("hm".into()));
    rig.usage(id);
    rig.send(id, ModelEvent::Stop(ending.clone()));
    let _ = rig.events[id - 1].send(None);
}

/// What a turn does about a response without an answer depends on how it ended.
#[test]
fn when_neither_answers_the_turn_gets_how_the_first_ended() {
    for ending in [StopReason::EndTurn, StopReason::MaxTokens] {
        for order in [[2, 1], [1, 2]] {
            let rig = Rig::new(None);
            let stream = rig.stream(true);
            rig.start();
            rig.clock.set(30_000);
            rig.start();
            say_nothing(&rig, order[0], &ending);
            rig.clock.settle();
            say_nothing(&rig, order[1], &ending);
            let response = collect_response(stream).unwrap();
            assert_eq!(response.text(), "");
            assert_eq!(response.stop, ending);
            assert_eq!(response.usage.output_tokens, 7);
            let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
            assert_eq!(dropped.attrs["attempt"], 2);
            assert_eq!(dropped.attrs["output_tokens"], 7);
            assert!(rig.started.try_recv().is_err());
        }
    }
}

#[test]
fn a_first_response_without_an_answer_alone_is_what_the_turn_gets_at_once() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    say_nothing(&rig, 1, &StopReason::EndTurn);
    assert_eq!(collect_response(stream).unwrap().text(), "");
    assert!(rig.started.try_recv().is_err());
}

#[test]
fn a_second_at_work_can_answer_after_the_first_came_to_nothing() {
    for refused in [false, true] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        let (_, second) = rig.start();
        rig.send(2, ModelEvent::ThinkingDelta("a good question".into()));
        if refused {
            let refusal = ModelError::SignInRefused {
                provider: None,
                why: "synthetic".into(),
            };
            rig.events[0].send(Some(Err(refusal))).unwrap();
        } else {
            say_nothing(&rig, 1, &StopReason::EndTurn);
        }
        rig.clock.settle();
        rig.clock.set(59_000);
        assert!(!second.is_cancelled());
        rig.send(2, ModelEvent::TextDelta("hello".into()));
        rig.end(2);
        assert_eq!(collect_response(stream).unwrap().text(), "hello");
        if !refused {
            let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
            assert_eq!(dropped.attrs["attempt"], 1);
            assert_eq!(dropped.attrs["output_tokens"], 7);
        }
        assert!(rig.started.try_recv().is_err());
    }
}

fn sign_in_refused() -> ModelError {
    ModelError::SignInRefused {
        provider: None,
        why: "synthetic".into(),
    }
}

/// Dropping the second here would fail the turn, or have a person sign in for nothing.
#[test]
fn a_quiet_second_can_still_answer_when_the_turn_cannot_ask_again() {
    for refused in [false, true] {
        for thinks in [false, true] {
            let mut rig = Rig::new(None);
            rig.ends_turn.blank = true;
            let stream = rig.stream(true);
            rig.start();
            rig.clock.set(30_000);
            let (_, second) = rig.start();
            if refused {
                rig.events[0].send(Some(Err(sign_in_refused()))).unwrap();
            } else {
                say_nothing(&rig, 1, &StopReason::EndTurn);
            }
            rig.clock.settle();
            if thinks {
                rig.clock.set(40_000);
                rig.send(2, ModelEvent::ThinkingDelta("hm".into()));
                rig.clock.settle();
            }
            rig.clock.set(200_000);
            assert!(!second.is_cancelled());
            rig.send(2, ModelEvent::TextDelta("hello".into()));
            rig.end(2);
            assert_eq!(collect_response(stream).unwrap().text(), "hello");
            assert!(rig.started.try_recv().is_err());
        }
    }
}

/// The turn can shorten a request that was too long, or go on from thinking that was cut off,
/// whatever became of the other one. Nothing gets around a policy's refusal.
#[test]
fn an_end_the_turn_can_mend_is_the_one_it_gets_unless_a_policy_refused_either() {
    let too_long = || Err(ModelError::ContextOverflow("synthetic".into()));
    let gave_up = || {
        Err(ModelError::RateLimited {
            retry_after_ms: Some(600_000),
        })
    };
    let policy = || Err(ModelError::Refused("synthetic".into()));
    let (blank, cut) = (|| Ok(StopReason::EndTurn), || Ok(StopReason::MaxTokens));
    for (first, second, gets_second) in [
        (gave_up(), too_long(), true),
        (Err(sign_in_refused()), too_long(), true),
        (blank(), too_long(), true),
        (blank(), cut(), true),
        (gave_up(), cut(), true),
        (cut(), blank(), false),
        (policy(), too_long(), false),
        (gave_up(), policy(), true),
        (Err(sign_in_refused()), policy(), true),
        (blank(), policy(), true),
    ] {
        for order in [[2, 1], [1, 2]] {
            let mut rig = Rig::new(None);
            rig.ends_turn.blank = true;
            let stream = rig.stream(true);
            rig.start();
            rig.clock.set(30_000);
            rig.start();
            for (nth, id) in order.into_iter().enumerate() {
                match [&first, &second][id - 1] {
                    Ok(stop) => say_nothing(&rig, id, stop),
                    Err(error) => rig.events[id - 1].send(Some(Err(error.clone()))).unwrap(),
                }
                // Once both have ended, the race is over and looks no more.
                if nth == 0 {
                    rig.clock.settle();
                }
            }
            let got = collect_response(stream).map(|response| response.stop);
            let expected = if gets_second { &second } else { &first };
            assert_eq!(&got, expected, "{first:?} and {second:?}");
            assert!(rig.started.try_recv().is_err());
        }
    }
}

fn older(answered: bool) -> ModelFallback {
    ModelFallback {
        from: "synthetic".into(),
        to: "older".into(),
        answered,
        ..ModelFallback::default()
    }
}

fn blocked() -> ModelError {
    ModelError::RefusedForNow {
        category: "synthetic".into(),
        fallback: Box::new(older(false)),
    }
}

/// The older model can be asked sooner than the second request, sent to the same one, can answer.
#[test]
fn a_block_that_an_older_model_may_take_over_is_what_the_turn_gets_at_once() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    let (_, second) = rig.start();
    rig.events[0].send(Some(Err(blocked()))).unwrap();
    assert_eq!(collect_response(stream), Err(blocked()));
    assert!(second.is_cancelled());
}

/// One that has taken over gets the blocked request whole or not at all, and can be blocked too:
/// then the next one is asked, however the other request ended.
#[test]
fn what_the_turn_can_mend_depends_on_whether_an_older_model_has_taken_over() {
    let too_long = || ModelError::ContextOverflow("synthetic".into());
    let gave_up = || ModelError::RateLimited {
        retry_after_ms: Some(600_000),
    };
    for (fallback, first, second, gets_second) in [
        (None, gave_up(), blocked(), true),
        (None, ModelError::Refused("flat".into()), blocked(), false),
        (Some(older(false)), blocked(), too_long(), false),
        (
            Some(older(false)),
            blocked(),
            ModelError::Refused("flat".into()),
            true,
        ),
        (Some(older(false)), gave_up(), too_long(), false),
        (Some(older(true)), gave_up(), too_long(), true),
        (Some(older(true)), blocked(), too_long(), false),
    ] {
        let mut rig = Rig::new(None);
        rig.fallback = fallback;
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        // The second ends first, so that the first's end can't already be the answer.
        rig.events[1].send(Some(Err(second.clone()))).unwrap();
        rig.clock.settle();
        rig.events[0].send(Some(Err(first.clone()))).unwrap();
        let expected = if gets_second { &second } else { &first };
        assert_eq!(collect_response(stream).as_ref(), Err(expected));
    }
}

#[test]
fn a_dropped_requests_usage_goes_to_the_older_model_that_took_over() {
    let mut rig = Rig::new(None);
    rig.fallback = Some(older(false));
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    let (second, _) = rig.start();
    assert_eq!(second.fallback, rig.fallback);
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "answer");
    rig.usage(1);
    rig.end(1);
    let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(dropped.attrs["model"], "older");
    assert_eq!(dropped.attrs["output_tokens"], 7);
}

/// While the second only waits to try again, nobody is working on the answer.
#[test]
fn a_second_put_off_is_waited_for_only_when_the_turn_cannot_ask_again() {
    for blank_fails in [false, true] {
        let (mut rig, waiting, go_on) = Rig::paused();
        rig.ends_turn.blank = blank_fails;
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        let busy = ModelError::RateLimited {
            retry_after_ms: Some(110_000),
        };
        rig.events[1].send(Some(Err(busy))).unwrap();
        waiting.recv_timeout(WATCHDOG).unwrap();
        say_nothing(&rig, 1, &StopReason::EndTurn);
        if blank_fails {
            rig.clock.settle();
            go_on.send(()).unwrap();
            rig.start();
            rig.send(3, ModelEvent::TextDelta("hello".into()));
            rig.end(3);
            assert_eq!(collect_response(stream).unwrap().text(), "hello");
        } else {
            assert_eq!(collect_response(stream).unwrap().text(), "");
            go_on.send(()).unwrap();
        }
    }
}

/// The turn goes on by itself, which is sooner than waiting for one that says nothing.
#[test]
fn a_silent_second_is_not_waited_for_when_the_turn_can_go_on_from_the_first() {
    for (ending, blank) in [
        (StopReason::EndTurn, false),
        (StopReason::MaxTokens, false),
        (StopReason::MaxTokens, true),
    ] {
        let mut rig = Rig::new(None);
        rig.ends_turn.blank = blank;
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        let (_, second) = rig.start();
        say_nothing(&rig, 1, &ending);
        rig.clock.settle();
        assert!(!second.is_cancelled());
        rig.clock.now.store(60_000, Ordering::SeqCst);
        assert_eq!(collect_response(stream).unwrap().stop, ending);
        assert!(second.is_cancelled());
        let _ = rig.events[1].send(None);
    }
}

#[test]
fn an_answer_that_has_begun_is_left_alone_however_slow_it_is() {
    for progress in [
        ModelEvent::TextDelta("slow ".into()),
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
        rig.clock.now.store(300_000, Ordering::SeqCst);
        // Long enough for a race that would ask again to have looked at the time.
        std::thread::sleep(Duration::from_millis(100));
        assert!(rig.started.try_recv().is_err());
        rig.send(1, ModelEvent::TextDelta("initial answer".into()));
        rig.end(1);
        assert_eq!(collect_response(stream).unwrap().text(), "initial answer");
        assert!(rig.started.try_recv().is_err());
    }
}

/// A dropped request that never got as far as a response still may have cost something.
#[test]
fn a_dropped_request_without_headers_is_counted_once_as_unknown() {
    let (release, header) = mpsc::channel();
    let rig = Rig::new(Some(header));
    let stream = rig.stream(true);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("second".into()));
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "second");
    rig.events[0]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    release.send(()).unwrap();
    let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(dropped.attrs["attempt"], 1);
    assert_eq!(dropped.attrs["usage_complete"], false);
    assert!(
        rig.discarded
            .recv_timeout(Duration::from_millis(50))
            .is_err()
    );
}

struct Chunks {
    chunks: mpsc::Receiver<String>,
    reading: mpsc::Sender<()>,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let _ = self.reading.send(());
        // Closed is the end of the response.
        let Ok(chunk) = self.chunks.recv_timeout(WATCHDOG) else {
            return Ok(0);
        };
        buf[..chunk.len()].copy_from_slice(chunk.as_bytes());
        Ok(chunk.len())
    }
}

/// Requests answered through a real decoder, a chunk at a time.
struct Wire {
    readers: Mutex<Vec<Chunks>>,
    started: mpsc::Sender<()>,
    responses_api: bool,
}

impl ModelExecutor for Wire {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        let reader = Box::new(self.readers.lock().unwrap().remove(0));
        self.started.send(()).unwrap();
        Ok(if self.responses_api {
            ouro_providers::wire::DecodedStream::boxed(
                reader,
                ouro_providers::responses::ResponsesDecoder::default(),
                cancel.clone(),
            )
        } else {
            ouro_providers::wire::DecodedStream::boxed(
                reader,
                ouro_providers::anthropic::AnthropicDecoder::default(),
                cancel.clone(),
            )
        })
    }
}

/// Waits to try again until the request is dropped.
struct WaitsUntilDropped;

impl ouro_providers::Sleeper for WaitsUntilDropped {
    fn sleep(&self, _: u64, cancel: &CancelToken) -> bool {
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }
}

struct WireRig {
    sink: Arc<Sink>,
    discarded: mpsc::Receiver<TelemetryEvent>,
    chunks: Vec<mpsc::Sender<String>>,
    reads: Vec<mpsc::Receiver<()>>,
    started: mpsc::Receiver<()>,
    clock: Arc<TestClock>,
    stream: ModelStream,
}

impl WireRig {
    fn new(responses_api: bool) -> Self {
        let (chunks, incoming): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
        let (reading, reads): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
        let (started, requests) = mpsc::channel();
        let clock = Arc::new(TestClock::default());
        let (discarded, usage) = mpsc::channel();
        let sink = Arc::new(Sink {
            memory: MemorySink::default(),
            discarded,
        });
        let model = RetryingExecutor::new(
            Arc::new(Wire {
                readers: Mutex::new(
                    incoming
                        .into_iter()
                        .zip(reading)
                        .map(|(chunks, reading)| Chunks { chunks, reading })
                        .collect(),
                ),
                started,
                responses_api,
            }),
            RetryPolicy::default(),
            clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(WaitsUntilDropped),
            sink.clone(),
        );
        let mut request = ModelRequest::new("outward", "synthetic", vec![]);
        request.silent_chat = Some("synthetic-chat".into());
        let stream = ask(&model, request, &CancelToken::new());
        requests.recv_timeout(WATCHDOG).unwrap();
        reads[0].recv_timeout(WATCHDOG).unwrap();
        Self {
            sink,
            discarded: usage,
            chunks,
            reads,
            started: requests,
            clock,
            stream,
        }
    }

    /// Sends the first request's next event, and waits until the race has seen it.
    fn first_sends(&self, event: &serde_json::Value) {
        self.chunks[0].send(format!("data: {event}\n\n")).unwrap();
        self.reads[0].recv_timeout(WATCHDOG).unwrap();
        self.clock.settle();
    }

    fn second_answers(&mut self) -> String {
        for event in [
            serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"text_delta","text":"second"}}),
            serde_json::json!({"type":"message_delta",
                "delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
            serde_json::json!({"type":"message_stop"}),
        ] {
            self.chunks[1].send(format!("data: {event}\n\n")).unwrap();
        }
        let stream = std::mem::replace(&mut self.stream, Box::new(std::iter::empty()));
        collect_response(stream).unwrap().text()
    }
}

fn thought() -> serde_json::Value {
    serde_json::json!({"type":"content_block_delta","index":0,
        "delta":{"type":"thinking_delta","thinking":"hm"}})
}

fn opened() -> serde_json::Value {
    serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":11}}})
}

#[test]
fn a_request_that_goes_silent_after_its_first_bytes_is_asked_again_too() {
    for (responses_api, first) in [
        (false, opened()),
        (false, serde_json::json!({"type":"ping"})),
        (false, thought()),
        (
            true,
            serde_json::json!({"type":"response.created","response":{"id":"r"}}),
        ),
        (
            true,
            serde_json::json!({"type":"response.reasoning_summary_text.delta","delta":"hm"}),
        ),
    ] {
        let mut rig = WireRig::new(responses_api);
        rig.clock.set(1_000);
        rig.first_sends(&first);
        rig.clock.set(30_999);
        assert!(rig.started.try_recv().is_err(), "too early after {first}");
        rig.clock.set(31_000);
        rig.started
            .recv_timeout(WATCHDOG)
            .unwrap_or_else(|_| panic!("not asked again after {first}"));
        if !responses_api {
            assert_eq!(rig.second_answers(), "second");
        }
    }
}

#[test]
fn a_request_that_keeps_sending_is_never_doubled() {
    let rig = WireRig::new(false);
    rig.first_sends(&serde_json::json!({"type":"content_block_start","index":1,
        "content_block":{"type":"tool_use","id":"read","name":"read","input":{}}}));
    let events = [
        serde_json::json!({"type":"ping"}),
        serde_json::json!({"type":"content_block_delta","index":1,
            "delta":{"type":"input_json_delta","partial_json":""}}),
    ];
    for (nth, event) in events.iter().cycle().take(20).enumerate() {
        rig.clock.set(20_000 * (nth as u64 + 1));
        rig.first_sends(event);
        assert!(rig.started.try_recv().is_err());
    }
}

fn overloaded() -> String {
    let error = serde_json::json!({"type":"error",
        "error":{"type":"overloaded_error","message":"synthetic"}});
    format!("data: {error}\n\n")
}

#[test]
fn a_dropped_request_that_had_broken_off_still_counts() {
    // It breaks with an error, or the connection just ends.
    for error in [Some(overloaded()), None] {
        let mut rig = WireRig::new(false);
        rig.first_sends(&opened());
        rig.clock.set(30_000);
        rig.started.recv_timeout(WATCHDOG).unwrap();
        match error {
            Some(error) => rig.chunks[0].send(error).unwrap(),
            None => rig.chunks[0] = mpsc::channel().0,
        }
        rig.clock.settle();
        assert_eq!(rig.second_answers(), "second");
        rig.sink = Arc::new(Sink {
            memory: MemorySink::default(),
            discarded: mpsc::channel().0,
        });
        let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(dropped.attrs["attempt"], 1);
        assert_eq!(dropped.attrs["input_tokens"], 11);
        assert_eq!(dropped.attrs["usage_complete"], false);
        assert_eq!(
            rig.discarded.recv_timeout(WATCHDOG),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}

#[test]
fn a_dropped_request_that_was_only_refused_counts_for_nothing() {
    let mut rig = WireRig::new(false);
    rig.clock.set(30_000);
    rig.started.recv_timeout(WATCHDOG).unwrap();
    rig.chunks[0].send(overloaded()).unwrap();
    // Refused for sure before it is dropped.
    let started = std::time::Instant::now();
    while !(rig.sink.memory.names().iter()).any(|name| name == "provider_retry") {
        assert!(started.elapsed() < WATCHDOG, "never refused");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.second_answers(), "second");
    // The race has ended once nothing can report any more.
    rig.sink = Arc::new(Sink {
        memory: MemorySink::default(),
        discarded: mpsc::channel().0,
    });
    assert_eq!(
        rig.discarded.recv_timeout(WATCHDOG),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

struct Down;

impl ModelExecutor for Down {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        Err(outage())
    }
}

#[test]
fn a_dropped_requests_usage_goes_to_the_fallback_that_worked_on_it() {
    let rig = Rig::new(None);
    let entry = |model: &str, executor: Arc<dyn ModelExecutor>| {
        ouro_providers::FailoverEntry::new("outward", "synthetic", model, executor)
    };
    let chain = ouro_providers::FailoverChain::new(
        "outward",
        vec![
            entry("synthetic", Arc::new(Down)),
            entry("fallback", rig.model.clone()),
        ],
        Arc::new(MemorySink::default()),
        rig.clock.clone(),
    )
    .unwrap();
    let model = RetryingExecutor::new(
        Arc::new(chain),
        RetryPolicy::default(),
        rig.clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        rig.sink.clone(),
    );
    let mut request = ModelRequest::new("outward", "synthetic", vec![]);
    request.silent_chat = Some("synthetic-chat".into());
    let stream = ask(&model, request, &rig.cancel);
    rig.start();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "answer");
    rig.usage(1);
    rig.end(1);
    let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(dropped.attrs["model"], "fallback");
    assert_eq!(dropped.attrs["output_tokens"], 7);
    assert_eq!(dropped.attrs["usage_complete"], true);
}

/// Says what it used and breaks off.
struct BreaksOff;

impl ModelExecutor for BreaksOff {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        let usage = ModelEvent::Usage(Usage {
            output_tokens: 5,
            ..Usage::default()
        });
        let cancel = cancel.clone();
        let breaks = std::iter::once_with(move || {
            cancel.model_broke_off(Usage::default());
            Err(outage())
        });
        Ok(Box::new(std::iter::once(Ok(usage)).chain(breaks)))
    }
}

#[test]
fn a_dropped_request_that_moved_to_the_fallback_partway_counts_for_both_models() {
    let rig = Rig::new(None);
    let entry = |model: &str, executor: Arc<dyn ModelExecutor>| {
        ouro_providers::FailoverEntry::new("outward", "synthetic", model, executor)
    };
    let chain = ouro_providers::FailoverChain::new(
        "outward",
        vec![
            entry("synthetic", Arc::new(BreaksOff)),
            entry("fallback", rig.model.clone()),
        ],
        Arc::new(MemorySink::default()),
        rig.clock.clone(),
    )
    .unwrap();
    let model = RetryingExecutor::new(
        Arc::new(chain),
        RetryPolicy::default(),
        rig.clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        rig.sink.clone(),
    );
    let mut request = ModelRequest::new("outward", "synthetic", vec![]);
    request.silent_chat = Some("synthetic-chat".into());
    let stream = ask(&model, request, &rig.cancel);
    rig.start();
    rig.clock.settle();
    rig.clock.set(30_000);
    rig.start();
    rig.send(2, ModelEvent::TextDelta("answer".into()));
    rig.end(2);
    assert_eq!(collect_response(stream).unwrap().text(), "answer");
    rig.usage(1);
    rig.end(1);
    for (model, tokens, complete) in [("synthetic", 5, false), ("fallback", 7, true)] {
        let dropped = rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(dropped.attrs["model"], model);
        assert_eq!(dropped.attrs["output_tokens"], tokens);
        assert_eq!(dropped.attrs["usage_complete"], complete);
    }
}

/// Its first request is dropped before it is sent, as one still getting its sign-in is.
struct NotSentYet {
    asked: AtomicBool,
    started: mpsc::Sender<()>,
}

impl ModelExecutor for NotSentYet {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        self.started.send(()).unwrap();
        if self.asked.swap(true, Ordering::SeqCst) {
            return Ok(Box::new(
                [
                    ModelEvent::TextDelta("second".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
                .into_iter()
                .map(Ok),
            ));
        }
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(ModelError::Cancelled)
    }
}

/// Fails a few times, each after a wait, and then waits for good.
struct Lost {
    clock: Arc<TestClock>,
    tries: AtomicU64,
    started: mpsc::Sender<()>,
    error: ModelError,
    /// Whether the provider sent the failure.
    heard: bool,
}

impl ModelExecutor for Lost {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        if self.tries.fetch_add(1, Ordering::SeqCst) < 2 {
            self.clock.now.fetch_add(10_000, Ordering::SeqCst);
            if self.heard {
                cancel.heard();
            }
            return Err(self.error.clone());
        }
        self.started.send(()).unwrap();
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(ModelError::Cancelled)
    }
}

fn ask_by(
    rig: &Rig,
    model: impl ModelExecutor + 'static,
    sink: &Arc<Sink>,
    cancel: &CancelToken,
) -> ModelStream {
    ask_telling(rig, model, sink, cancel, None)
}

fn ask_telling(
    rig: &Rig,
    model: impl ModelExecutor + 'static,
    sink: &Arc<Sink>,
    cancel: &CancelToken,
    on_backup: Option<BackupTeller>,
) -> ModelStream {
    let model = RetryingExecutor::new(
        Arc::new(model),
        RetryPolicy::default(),
        rig.clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        sink.clone(),
    );
    let mut request = ModelRequest::new("outward", "synthetic", vec![]);
    request.silent_chat = Some("synthetic-chat".into());
    request.on_backup = on_backup;
    ask(&model, request, cancel)
}

#[test]
fn a_dropped_request_that_was_never_sent_counts_for_nothing() {
    let rig = Rig::new(None);
    let (started, requests) = mpsc::channel();
    let (discarded, usage) = mpsc::channel();
    let sink = Arc::new(Sink {
        memory: MemorySink::default(),
        discarded,
    });
    let model = NotSentYet {
        asked: AtomicBool::new(false),
        started,
    };
    let stream = ask_by(&rig, model, &sink, &rig.cancel);
    drop(sink);
    requests.recv_timeout(WATCHDOG).unwrap();
    rig.clock.set(30_000);
    assert_eq!(collect_response(stream).unwrap().text(), "second");
    // The race has ended once nothing can report any more.
    assert_eq!(
        usage.recv_timeout(WATCHDOG),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn thirty_seconds_spent_on_lost_connections_are_silence_too() {
    let unreachable = ModelError::Unreachable("synthetic".into());
    for (error, heard, second_at) in [
        (unreachable, false, 30_000),
        (outage(), false, 30_000),
        // The third try starts at 20 s, after a provider said twice that it can't.
        (outage(), true, 50_000),
    ] {
        let rig = Rig::new(None);
        let (started, requests) = mpsc::channel();
        let model = Lost {
            clock: rig.clock.clone(),
            tries: AtomicU64::new(0),
            started,
            error,
            heard,
        };
        let _stream = ask_by(&rig, model, &rig.sink, &rig.cancel);
        requests.recv_timeout(WATCHDOG).unwrap();
        rig.clock.settle();
        rig.clock.set(second_at - 1);
        assert!(requests.try_recv().is_err(), "before {second_at}");
        rig.clock.set(second_at);
        requests
            .recv_timeout(WATCHDOG)
            .unwrap_or_else(|_| panic!("not asked again at {second_at}"));
        rig.cancel.cancel();
    }
}

#[test]
fn a_wait_to_try_again_is_silence_only_after_a_lost_connection() {
    for refused in [false, true] {
        let mut rig = Rig::new(None);
        let (waits, waiting) = mpsc::channel();
        let (go_on, over) = mpsc::channel();
        rig.executor = RetryingExecutor::new(
            rig.model.clone(),
            RetryPolicy::default(),
            rig.clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(Paused {
                waits,
                over: Mutex::new(over),
            }),
            rig.sink.clone(),
        );
        let stream = rig.stream(true);
        let (_, first) = rig.start();
        rig.clock.set(10_000);
        if refused {
            first.heard();
        }
        rig.events[0].send(Some(Err(outage()))).unwrap();
        waiting.recv_timeout(WATCHDOG).unwrap();
        rig.clock.settle();
        rig.clock.set(29_999);
        assert!(rig.started.try_recv().is_err());
        rig.clock.set(30_000);
        if refused {
            rig.clock.set(60_000);
            assert!(rig.started.try_recv().is_err(), "asked beside a wait");
            go_on.send(()).unwrap();
            rig.start();
            rig.clock.set(89_999);
            assert!(rig.started.try_recv().is_err());
            rig.clock.set(90_000);
            rig.start();
        } else {
            rig.start();
            go_on.send(()).unwrap();
            rig.start();
        }
        rig.send(3, ModelEvent::TextDelta("answer".into()));
        rig.end(3);
        assert_eq!(collect_response(stream).unwrap().text(), "answer");
        assert!(rig.started.try_recv().is_err());
    }
}

/// Fails with `error` 10 s after it was asked.
struct FailsAfterAWait {
    clock: Arc<TestClock>,
    error: ModelError,
    heard: bool,
}

impl ModelExecutor for FailsAfterAWait {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        let now = self.clock.now.load(Ordering::SeqCst);
        self.clock.set(now + 10_000);
        if self.heard {
            cancel.heard();
        }
        Err(self.error.clone())
    }
}

#[test]
fn moving_to_a_fallback_ends_the_silence_only_when_the_first_provider_answered() {
    let unreachable = ModelError::Unreachable("synthetic".into());
    for (error, heard, second_at) in [
        (unreachable, false, 30_000),
        (outage(), false, 30_000),
        (outage(), true, 40_000),
    ] {
        let rig = Rig::new(None);
        let entry = |model: &str, executor: Arc<dyn ModelExecutor>| {
            ouro_providers::FailoverEntry::new("outward", "synthetic", model, executor)
        };
        let down = FailsAfterAWait {
            clock: rig.clock.clone(),
            error,
            heard,
        };
        let chain = ouro_providers::FailoverChain::new(
            "outward",
            vec![
                entry("synthetic", Arc::new(down)),
                entry("fallback", rig.model.clone()),
            ],
            Arc::new(MemorySink::default()),
            rig.clock.clone(),
        )
        .unwrap();
        let stream = ask_by(&rig, chain, &rig.sink, &rig.cancel);
        rig.start();
        rig.clock.settle();
        rig.clock.set(second_at - 1);
        assert!(
            rig.started.try_recv().is_err(),
            "asked again before {second_at}"
        );
        rig.clock.set(second_at);
        rig.start();
        rig.send(2, ModelEvent::TextDelta("answer".into()));
        rig.end(2);
        assert_eq!(collect_response(stream).unwrap().text(), "answer");
        rig.end(1);
    }
}

/// Out for one of the requests it gets, counted from 0, and asks `model` for the others.
struct OutFor {
    nth: u64,
    asked: AtomicU64,
    model: Arc<Controlled>,
}

impl ModelExecutor for OutFor {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.asked.fetch_add(1, Ordering::SeqCst) == self.nth {
            return Err(outage());
        }
        self.model.complete(request, cancel)
    }
}

#[derive(Default)]
struct Teller(Mutex<Vec<AnsweredBy>>);

impl OnBackup for Teller {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        Some(format!("{} stands in", stand_in.backup))
    }

    fn answered(&self, _: &str, by: AnsweredBy, _: &str) {
        self.0.lock().unwrap().push(by);
    }

    fn answer_ended(&self, _: Reached) {}
}

#[test]
fn only_the_request_whose_answer_is_used_says_which_model_answered() {
    for (out_for, by) in [(1, AnsweredBy::BackupText), (0, AnsweredBy::Main)] {
        let rig = Rig::new(None);
        let main = OutFor {
            nth: out_for,
            asked: AtomicU64::new(0),
            model: rig.model.clone(),
        };
        let entry = |model: &str, executor: Arc<dyn ModelExecutor>| {
            ouro_providers::FailoverEntry::new("outward", "synthetic", model, executor)
        };
        let chain = ouro_providers::FailoverChain::new(
            "outward",
            vec![
                entry("main", Arc::new(main)),
                entry("backup", rig.model.clone()),
            ],
            Arc::new(MemorySink::default()),
            rig.clock.clone(),
        )
        .unwrap();
        let teller = Arc::new(Teller::default());
        let on_backup = Some(BackupTeller(teller.clone()));
        let stream = ask_telling(&rig, chain, &rig.sink, &rig.cancel, on_backup);
        let first = rig.start().0;
        rig.clock.set(30_000);
        let second = rig.start().0;
        for request in [&first, &second] {
            let told = request
                .messages
                .iter()
                .map(Message::text)
                .collect::<String>();
            assert_eq!(told.contains("stands in"), request.model == "backup");
        }
        assert_ne!(first.model, second.model);

        rig.send(2, ModelEvent::TextDelta("the answer".into()));
        rig.end(2);
        assert_eq!(collect_response(stream).unwrap().text(), "the answer");
        rig.send(
            1,
            ModelEvent::TextDelta("a whole answer nobody gets".into()),
        );
        rig.usage(1);
        rig.end(1);
        rig.discarded.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(*teller.0.lock().unwrap(), [by]);
    }
}
