//! One extra request beside a silent chat request. Only the chosen stream leaves here.

use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, Usage,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

// Ari chose 30 s in #4823 (2026-12-28): a chat needn't wait for a silent request's
// 300 s provider timeout. Product requirement, not a measured provider percentile.
const SILENT_MS: u64 = 30_000;

enum Reply {
    Event(usize, Result<ModelEvent, ModelError>),
    End(usize),
}

#[derive(Default)]
struct SelectedUsage {
    finished: Option<(usize, Usage, bool)>,
    abandoned: bool,
}

struct Accounting {
    selected: Mutex<SelectedUsage>,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    session: String,
    model: String,
}

impl Accounting {
    fn update(&self, change: impl FnOnce(&mut SelectedUsage)) {
        let mut selected = self.selected.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut selected);
        if !selected.abandoned {
            return;
        }
        let Some((id, usage, complete)) = selected.finished.take() else {
            return;
        };
        if usage == Usage::default() && complete {
            return;
        }
        self.discard(id, usage, complete);
    }

    fn discard(&self, id: usize, usage: Usage, complete: bool) {
        self.sink.emit(
            TelemetryEvent::new(
                "providers",
                "silent_chat_discarded_usage",
                Level::Warn,
                self.clock.now_ms(),
            )
            .attr("session_id", self.session.as_str())
            .attr("model", self.model.as_str())
            .attr("attempt", id)
            .attr("input_tokens", usage.input_tokens)
            .attr("output_tokens", usage.output_tokens)
            .attr("cache_read_tokens", usage.cache_read_tokens)
            .attr("cache_write_tokens", usage.cache_write_tokens)
            .attr("usage_complete", complete),
        );
    }
}

pub(crate) fn start(
    model: Arc<dyn ModelExecutor>,
    request: &ModelRequest,
    cancel: &CancelToken,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
) -> Result<ModelStream, ModelError> {
    let mut request = request.clone();
    let session = request.silent_chat.take().ok_or_else(|| {
        ModelError::Invalid("silent chat request has no host-selected session".into())
    })?;
    let started = clock.now_ms();
    let cancel = cancel.child();
    let running = cancel.clone();
    let accounting = Arc::new(Accounting {
        selected: Mutex::new(SelectedUsage::default()),
        clock: clock.clone(),
        sink: sink.clone(),
        session: session.clone(),
        model: request.model.clone(),
    });
    let recording = accounting.clone();
    let (out, received) = mpsc::channel();
    std::thread::Builder::new()
        .name("ouro-chat-race".into())
        .spawn(move || {
            std::thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                let may_hedge = Arc::new(AtomicBool::new(true));
                let first = running.child();
                let second = running.child();
                let initial_beats = first.beats();
                let launch = |id, token: CancelToken| {
                    let tx = tx.clone();
                    let may_hedge = Arc::clone(&may_hedge);
                    let model = Arc::clone(&model);
                    let request = &request;
                    let clock = &clock;
                    let sink = &sink;
                    let session = &session;
                    scope.spawn(move || {
                        let mut usage = Usage::default();
                        let mut reported_usage = false;
                        let mut stopped = false;
                        let mut failed = false;
                        let mut accepted = false;
                        let ran =
                            ouro_core::panics::catch(|| match model.complete(request, &token) {
                                Ok(stream) => {
                                    accepted = true;
                                    for event in stream {
                                        if let Ok(ModelEvent::Usage(u)) = &event {
                                            usage.add(u);
                                            reported_usage = true;
                                        }
                                        stopped |= matches!(event, Ok(ModelEvent::Stop(_)));
                                        failed |= event.is_err();
                                        let error = event.is_err();
                                        may_hedge.store(false, Ordering::SeqCst);
                                        if !token.is_cancelled() {
                                            let _ = tx.send(Reply::Event(id, event));
                                        }
                                        if error {
                                            break;
                                        }
                                    }
                                }
                                Err(error) => {
                                    failed = true;
                                    let _ = tx.send(Reply::Event(id, Err(error)));
                                }
                            });
                        if let Err(error) = ran {
                            failed = true;
                            sink.emit(
                                TelemetryEvent::new(
                                    "providers",
                                    "silent_chat_attempt_error",
                                    Level::Error,
                                    clock.now_ms(),
                                )
                                .attr("session_id", session.as_str())
                                .attr("error", error),
                            );
                            let _ = tx.send(Reply::Event(
                                id,
                                Err(ModelError::Unavailable(
                                    "chat request worker panicked".into(),
                                )),
                            ));
                        }
                        may_hedge.store(false, Ordering::SeqCst);
                        let _ = tx.send(Reply::End(id));
                        (id, usage, reported_usage && stopped && !failed, accepted)
                    })
                };
                let initial = launch(1, first.clone());
                let mut extra = None;
                let mut winner = None;
                let mut ended = [false; 2];
                let mut errors = [None, None];
                let mut pending = [Vec::new(), Vec::new()];
                let mut preface = [Vec::new(), Vec::new()];
                loop {
                    if running.is_cancelled() {
                        let _ = out.send(Err(ModelError::Cancelled));
                        break;
                    }
                    // Drain already-arrived events before deciding that the request is silent.
                    let reply = match rx.try_recv() {
                        Ok(reply) => Some(reply),
                        Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => None,
                    };
                    let reply = match reply {
                        Some(reply) => Some(reply),
                        None => {
                            if extra.is_none()
                                && clock.now_ms().saturating_sub(started) >= SILENT_MS
                                && first.beats() == initial_beats
                                && may_hedge
                                    .compare_exchange(
                                        true,
                                        false,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    )
                                    .is_ok()
                            {
                                sink.emit(
                                    TelemetryEvent::new(
                                        "providers",
                                        "silent_chat_second_attempt",
                                        Level::Info,
                                        clock.now_ms(),
                                    )
                                    .attr("session_id", session.as_str())
                                    .attr("model", request.model.as_str()),
                                );
                                extra = Some(launch(2, second.clone()));
                            }
                            match rx.recv_timeout(Duration::from_millis(10)) {
                                Ok(reply) => Some(reply),
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    };
                    let Some(reply) = reply else { continue };
                    let (id, event) = match reply {
                        Reply::Event(id, event) => (id, Some(event)),
                        Reply::End(id) => {
                            ended[id - 1] = true;
                            if winner.is_none() && errors[id - 1].is_none() && extra.is_some() {
                                errors[id - 1] = Some(ModelError::Invalid(
                                    "model stream ended before any response".into(),
                                ));
                            }
                            (id, None)
                        }
                    };
                    if winner.is_none() {
                        match event {
                            Some(Err(error)) => {
                                errors[id - 1] = Some(error);
                                if extra.is_none() {
                                    break;
                                }
                                continue;
                            }
                            Some(Ok(ModelEvent::Usage(u))) => {
                                pending[id - 1].push(Ok(ModelEvent::Usage(u)));
                                continue;
                            }
                            Some(Ok(ref event))
                                if extra.is_some()
                                    && matches!(
                                        event,
                                        ModelEvent::TextDelta(text) if text.trim().is_empty()
                                    ) =>
                            {
                                preface[id - 1].push(event.clone());
                                continue;
                            }
                            Some(Ok(ref event))
                                if extra.is_some()
                                    && matches!(
                                        event,
                                        ModelEvent::ThinkingDelta(_)
                                            | ModelEvent::Block(
                                                ouro_core::ContentBlock::Thinking { .. }
                                                    | ouro_core::ContentBlock::RedactedThinking { .. }
                                            )
                                    ) =>
                            {
                                preface[id - 1].push(event.clone());
                                continue;
                            }
                            Some(Ok(ModelEvent::Stop(_))) if extra.is_some() => {
                                errors[id - 1] = Some(ModelError::Invalid(
                                    "model stream ended before any response".into(),
                                ));
                                continue;
                            }
                            _ => {
                                if errors[id - 1].is_some() {
                                    if extra.is_none() || ended.iter().all(|done| *done) {
                                        break;
                                    }
                                    continue;
                                }
                                winner = Some(id);
                                if id == 1 {
                                    second.cancel();
                                } else {
                                    first.cancel();
                                }
                                for buffered in preface[id - 1].drain(..) {
                                    if out.send(Ok(buffered)).is_err() {
                                        running.cancel();
                                    }
                                }
                            }
                        }
                    }
                    if winner == Some(id) {
                        let succeeded = match &event {
                            Some(Ok(ModelEvent::Stop(ouro_core::StopReason::Other(reason)))) => {
                                ModelError::refusal(reason).is_none()
                            }
                            None | Some(Ok(ModelEvent::Stop(_))) => true,
                            _ => false,
                        };
                        if succeeded {
                            for buffered in pending[id - 1].drain(..) {
                                if out.send(buffered).is_err() {
                                    running.cancel();
                                }
                            }
                        }
                        match event {
                            Some(Ok(ModelEvent::Usage(usage))) => {
                                // A failed collector drops its accumulated usage, so release
                                // these counts only with a successful terminal event or EOF.
                                pending[id - 1].push(Ok(ModelEvent::Usage(usage)));
                            }
                            Some(event) => {
                                let failed = event.is_err();
                                if out.send(event).is_err() || failed {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
                if winner.is_none()
                    && !running.is_cancelled()
                    && let Some(error) = errors.into_iter().flatten().next()
                {
                    let _ = out.send(Err(error));
                }
                // Closing the winning stream releases its collector and tools immediately.
                // The owned coordinator, not the turn, waits for the cancelled request.
                drop(out);
                first.cancel();
                second.cancel();
                let workers = [Some(initial), extra];
                for worker in workers.into_iter().flatten() {
                    match worker.join() {
                        Ok((id, usage, complete, true)) if winner != Some(id) => {
                            recording.discard(id, usage, complete);
                        }
                        Ok((id, usage, complete, _)) if winner == Some(id) => {
                            recording.update(|selected| {
                                selected.finished = Some((id, usage, complete));
                            });
                        }
                        Ok(_) => {}
                        Err(_) => sink.emit(
                            TelemetryEvent::new(
                                "providers",
                                "silent_chat_attempt_error",
                                Level::Error,
                                clock.now_ms(),
                            )
                            .attr("session_id", session.as_str())
                            .attr("error", "worker panicked"),
                        ),
                    }
                }
            });
        })
        .map_err(|error| {
            ModelError::Unavailable(format!("could not start chat request: {error}"))
        })?;
    Ok(Box::new(Receiving {
        received,
        cancel,
        accounting,
        ended: false,
    }))
}

struct Receiving {
    received: mpsc::Receiver<Result<ModelEvent, ModelError>>,
    cancel: CancelToken,
    accounting: Arc<Accounting>,
    ended: bool,
}

impl Iterator for Receiving {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        if self.cancel.is_cancelled() {
            self.accounting.update(|selected| selected.abandoned = true);
            self.ended = true;
            return Some(Err(ModelError::Cancelled));
        }
        match self.received.recv() {
            Ok(event) => {
                if let Ok(ModelEvent::Stop(reason)) = &event {
                    self.ended = match reason {
                        ouro_core::StopReason::Other(reason) => {
                            ModelError::refusal(reason).is_none()
                        }
                        _ => true,
                    };
                }
                Some(event)
            }
            Err(_) => {
                self.ended = true;
                None
            }
        }
    }
}

impl Drop for Receiving {
    fn drop(&mut self) {
        if !self.ended {
            self.accounting.update(|selected| selected.abandoned = true);
        }
        self.cancel.cancel();
    }
}
