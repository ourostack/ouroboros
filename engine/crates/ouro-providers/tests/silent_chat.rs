use ouro_core::telemetry::{MemorySink, TelemetryEvent, TelemetrySink};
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
    Box::new(Asked {
        asking: Some(std::thread::spawn(move || {
            executor.complete(&request, &token)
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
        Ok(Box::new(std::iter::from_fn(move || {
            incoming.recv_timeout(WATCHDOG).unwrap()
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
}

impl Rig {
    fn new(header: Option<mpsc::Receiver<()>>) -> Self {
        let (started, received) = mpsc::channel();
        let (discarded, usage) = mpsc::channel();
        let (events, incoming) = (0..2).map(|_| mpsc::channel()).unzip();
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
        }
    }

    fn stream(&self, chat: bool) -> ModelStream {
        let mut request =
            ModelRequest::new("outward", "synthetic", vec![Message::user_text("hello")]);
        request.silent_chat = chat.then(|| "synthetic-chat".into());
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
            }),
        );
    }
}

#[test]
fn streamed_tool_arguments_disarm_the_second_attempt_before_a_model_event() {
    struct Reader {
        chunks: mpsc::Receiver<Vec<u8>>,
        reading: mpsc::Sender<()>,
    }

    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reading.send(()).unwrap();
            let chunk = self.chunks.recv_timeout(WATCHDOG).unwrap();
            assert!(chunk.len() <= buf.len());
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    struct WireModel {
        reader: Mutex<Option<Reader>>,
        started: mpsc::Sender<()>,
    }

    impl ModelExecutor for WireModel {
        fn complete(
            &self,
            _: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.started.send(()).unwrap();
            Ok(ouro_providers::wire::DecodedStream::boxed(
                Box::new(self.reader.lock().unwrap().take().unwrap()),
                ouro_providers::anthropic::AnthropicDecoder::default(),
                cancel.clone(),
            ))
        }
    }

    let (chunks, incoming) = mpsc::channel();
    let (reading, reads) = mpsc::channel();
    let (started, requests) = mpsc::channel();
    let clock = Arc::new(TestClock::default());
    let model = RetryingExecutor::new(
        Arc::new(WireModel {
            reader: Mutex::new(Some(Reader {
                chunks: incoming,
                reading,
            })),
            started,
        }),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        Arc::new(MemorySink::default()),
    );
    let mut request = ModelRequest::new("outward", "synthetic", vec![]);
    request.silent_chat = Some("synthetic-chat".into());
    let stream = ask(&model, request, &CancelToken::new());
    requests.recv_timeout(WATCHDOG).unwrap();
    reads.recv_timeout(WATCHDOG).unwrap();
    let event = |value: serde_json::Value| format!("data: {value}\n\n");
    chunks
        .send(
            (event(serde_json::json!({"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":"read","name":"read","input":{}}}))
                + &event(serde_json::json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"input_json_delta","partial_json":"{\"query\":\""}})))
                .into_bytes(),
        )
        .unwrap();
    // The next read begins only after the previous bytes have beaten and decoded.
    reads.recv_timeout(WATCHDOG).unwrap();
    clock.set(30_000);
    assert!(requests.try_recv().is_err());
    chunks
        .send(
            event(serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":"slow"}}))
            .into_bytes(),
        )
        .unwrap();
    reads.recv_timeout(WATCHDOG).unwrap();
    clock.set(300_000);
    assert!(requests.try_recv().is_err());
    chunks
        .send(
            (event(serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":"\"}"}}))
                + &event(serde_json::json!({"type":"content_block_stop","index":0}))
                + &event(serde_json::json!({"type":"message_delta",
                    "delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}))
                + &event(serde_json::json!({"type":"message_stop"})))
                .into_bytes(),
        )
        .unwrap();
    let response = collect_response(stream).unwrap();
    assert_eq!(
        response.blocks,
        vec![ContentBlock::tool_use(
            "read",
            "read",
            serde_json::json!({"query":"slow"})
        )]
    );
    assert_eq!(response.usage.output_tokens, 7);
    assert!(requests.try_recv().is_err());
}

#[test]
fn an_answerless_preface_cannot_displace_the_other_answer() {
    for empty in [1, 2] {
        for preface in [
            ModelEvent::TextDelta(String::new()),
            ModelEvent::TextDelta(" \n".into()),
            ModelEvent::ThinkingDelta("still thinking".into()),
        ] {
            let rig = Rig::new(None);
            let stream = rig.stream(true);
            rig.start();
            rig.clock.set(30_000);
            rig.start();
            rig.send(empty, preface);
            rig.usage(empty);
            rig.end(empty);
            let winner = 3 - empty;
            rig.send(winner, ModelEvent::TextDelta("valid answer".into()));
            rig.usage(winner);
            rig.end(winner);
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
}

#[test]
fn cancellation_between_usage_and_stop_keeps_the_failed_collectors_totals() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    rig.start();
    rig.send(1, ModelEvent::TextDelta("answer".into()));
    rig.usage(1);
    rig.end(1);
    let cancel = rig.cancel.clone();
    let stream = Box::new(stream.inspect(move |event| {
        if matches!(event, Ok(ModelEvent::Usage(_))) {
            cancel.cancel();
        }
    }));
    assert_eq!(collect_response(stream), Err(ModelError::Cancelled));
    let usage = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(usage.attrs["input_tokens"], 11);
    assert_eq!(usage.attrs["output_tokens"], 7);
    assert_eq!(usage.attrs["cache_read_tokens"], 3);
    assert_eq!(usage.attrs["cache_write_tokens"], 2);
    assert_eq!(usage.attrs["usage_complete"], true);
    assert!(rig.started.try_recv().is_err());
}

#[test]
fn real_anthropic_partial_usage_survives_failed_collection() {
    let transport = Arc::new(ouro_providers::FakeTransport::new());
    transport.push(ouro_providers::FakeResponse::sse(concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":",
        "{\"input_tokens\":11,\"output_tokens\":1,\"cache_read_input_tokens\":3,",
        "\"cache_creation_input_tokens\":2}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,",
        "\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
    )));
    let (discarded, accounted) = mpsc::channel();
    let executor = RetryingExecutor::new(
        Arc::new(ouro_providers::AnthropicProvider::new(
            ouro_providers::AnthropicConfig::new("synthetic-key"),
            transport,
        )),
        RetryPolicy {
            max_wait_ms: 0,
            ..RetryPolicy::default()
        },
        Arc::new(ManualClock::new(0)),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::new()),
        Arc::new(Sink {
            memory: MemorySink::default(),
            discarded,
        }),
    );
    let mut request = ModelRequest::new("outward", "synthetic", vec![]);
    request.silent_chat = Some("synthetic-chat".into());
    assert!(matches!(
        collect_response(executor.complete(&request, &CancelToken::new()).unwrap()),
        Err(ModelError::Unavailable(_))
    ));
    let usage = accounted.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(usage.attrs["input_tokens"], 11);
    assert_eq!(usage.attrs["output_tokens"], 1);
    assert_eq!(usage.attrs["cache_read_tokens"], 3);
    assert_eq!(usage.attrs["cache_write_tokens"], 2);
    assert_eq!(usage.attrs["usage_complete"], false);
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
    assert_eq!(initial, extra);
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
fn an_empty_terminal_response_cannot_displace_the_other_answer() {
    for empty in [1, 2] {
        let rig = Rig::new(None);
        let stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        rig.usage(empty);
        rig.end(empty);
        let winner = 3 - empty;
        rig.send(winner, ModelEvent::TextDelta("valid answer".into()));
        rig.usage(winner);
        rig.end(winner);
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
fn dropping_before_a_second_attempt_keeps_available_usage() {
    let rig = Rig::new(None);
    let stream = rig.stream(true);
    let (_, initial) = rig.start();
    drop(stream);
    assert!(initial.is_cancelled());
    rig.usage(1);
    rig.events[0]
        .send(Some(Err(ModelError::Cancelled)))
        .unwrap();
    let discarded = rig.discarded.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(discarded.attrs["attempt"], 1);
    assert_eq!(discarded.attrs["input_tokens"], 11);
    assert_eq!(discarded.attrs["output_tokens"], 7);
    assert_eq!(discarded.attrs["cache_read_tokens"], 3);
    assert_eq!(discarded.attrs["cache_write_tokens"], 2);
    assert_eq!(discarded.attrs["usage_complete"], false);
    assert!(rig.started.try_recv().is_err());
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
fn dropping_a_selected_stream_keeps_its_delayed_usage() {
    for winner in [1, 2] {
        let rig = Rig::new(None);
        let mut stream = rig.stream(true);
        rig.start();
        rig.clock.set(30_000);
        rig.start();
        rig.send(winner, ModelEvent::TextDelta("partial answer".into()));
        assert_eq!(
            stream.next(),
            Some(Ok(ModelEvent::TextDelta("partial answer".into())))
        );
        drop(stream);
        for id in [1, 2] {
            rig.usage(id);
            rig.end(id);
        }
        let mut attempts = Vec::new();
        for _ in 0..2 {
            let usage = rig.discarded.recv_timeout(WATCHDOG).unwrap();
            attempts.push(usage.attrs["attempt"].as_u64().unwrap());
            assert_eq!(usage.attrs["output_tokens"], 7);
        }
        attempts.sort();
        assert_eq!(attempts, [1, 2]);
    }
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
