//! A chat's request that hears nothing back is asked once more beside itself, and the first of
//! the two to answer is the answer. The first request goes as it would alone, its retries
//! included: a second one can only bring the answer sooner.

use crate::retry::{RetryingExecutor, Tries, is_retryable};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelRequest, ModelStream, Usage,
};
use std::sync::{Arc, mpsc};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

// 30 s: Ari chose it in #4823 (2026-12-28), so that a chat needn't wait out a silent request's
// 300 s read timeout. A product choice, not a measured percentile.
const SILENT_MS: u64 = 30_000;
// 10 ms: how soon silence and a cancelled turn are seen; a guess nobody can feel, not a limit.
const LOOK_EVERY: Duration = Duration::from_millis(10);

/// What one request sent, or that it ended.
type Reply = (usize, Option<Result<ModelEvent, ModelError>>);
type Out = mpsc::Sender<Result<ModelEvent, ModelError>>;

/// What a request left when it ended.
struct Spent {
    usage: Usage,
    /// Whether `usage` is all it used.
    complete: bool,
    failed: bool,
}

struct Asked<'scope> {
    cancel: CancelToken,
    tries: Arc<Tries>,
    worker: ScopedJoinHandle<'scope, Spent>,
    /// What came before any of the answer did, such as thinking.
    held: Vec<ModelEvent>,
    /// How it ended when it did so without an answer.
    ended: Option<Result<(), ModelError>>,
}

struct Race {
    model: RetryingExecutor,
    request: ModelRequest,
    session: String,
    cancel: CancelToken,
}

pub(crate) fn start(
    model: &RetryingExecutor,
    request: &ModelRequest,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    let mut request = request.clone();
    let session = request.silent_chat.take().unwrap_or_default();
    let cancel = cancel.child();
    let race = Race {
        model: model.clone(),
        request,
        session,
        cancel: cancel.clone(),
    };
    let (out, received) = mpsc::channel();
    // It outlives the turn while a dropped request's read is still blocked.
    std::thread::Builder::new()
        .name("ouro-chat-race".into())
        .spawn(move || race.run(out))
        .map_err(|error| {
            ModelError::Unavailable(format!("could not start chat request: {error}"))
        })?;
    Ok(Box::new(Answer {
        received,
        cancel,
        ended: false,
    }))
}

impl Race {
    fn run(self, out: Out) {
        std::thread::scope(|scope| {
            let (replies, incoming) = mpsc::channel();
            let mut asked = Vec::new();
            let winner = self.first_answer(scope, &replies, &incoming, &mut asked, &out);
            if let Some(winner) = winner {
                for (id, request) in asked.iter().enumerate() {
                    if id != winner {
                        request.cancel.cancel();
                    }
                }
                self.relay(winner, &mut asked[winner], &incoming, &out);
            }
            // The turn goes on at once; only this thread waits for a dropped request to end.
            drop(out);
            for request in &asked {
                request.cancel.cancel();
            }
            let twice = asked.len() > 1;
            for (id, request) in asked.into_iter().enumerate() {
                let Ok(spent) = request.worker.join() else {
                    continue;
                };
                let known = spent.usage != Usage::default();
                if twice
                    && winner != Some(id)
                    && (known || !spent.failed || request.tries.out_since().is_some())
                {
                    self.dropped(id, &spent);
                }
            }
        });
    }

    fn ask<'scope, 'env>(
        &'env self,
        scope: &'scope Scope<'scope, 'env>,
        id: usize,
        replies: &mpsc::Sender<Reply>,
    ) -> Asked<'scope> {
        let cancel = self.cancel.child();
        let tries = Arc::new(Tries::default());
        let worker = {
            let (cancel, tries, replies) = (cancel.clone(), Arc::clone(&tries), replies.clone());
            scope.spawn(move || {
                let mut spent = Spent {
                    usage: Usage::default(),
                    complete: false,
                    failed: false,
                };
                let ran = ouro_core::panics::catch(|| {
                    let stream = match self.model.stream(&self.request, &cancel, tries) {
                        Ok(stream) => stream,
                        Err(error) => Box::new(std::iter::once(Err(error))),
                    };
                    let (mut reported, mut stopped) = (false, false);
                    for event in stream {
                        match &event {
                            Ok(ModelEvent::Usage(usage)) => {
                                spent.usage.add(usage);
                                reported = true;
                            }
                            Ok(ModelEvent::Stop(_)) => stopped = true,
                            Ok(_) => {}
                            Err(_) => spent.failed = true,
                        }
                        let _ = replies.send((id, Some(event)));
                        if spent.failed {
                            break;
                        }
                    }
                    spent.complete = reported && stopped && !spent.failed;
                });
                if let Err(error) = ran {
                    spent.failed = true;
                    self.report("silent_chat_attempt_error", Level::Error, |event| {
                        event.attr("error", error)
                    });
                    let error = ModelError::Unavailable("chat request worker panicked".into());
                    let _ = replies.send((id, Some(Err(error))));
                }
                let _ = replies.send((id, None));
                spent
            })
        };
        Asked {
            cancel,
            tries,
            worker,
            held: Vec::new(),
            ended: None,
        }
    }

    /// Asks, asks a second time after a silence, and waits for one of the two to answer. When
    /// neither does, the turn gets what the first came to. `None` once the turn is cancelled.
    fn first_answer<'scope, 'env>(
        &'env self,
        scope: &'scope Scope<'scope, 'env>,
        replies: &mpsc::Sender<Reply>,
        incoming: &mpsc::Receiver<Reply>,
        asked: &mut Vec<Asked<'scope>>,
        out: &Out,
    ) -> Option<usize> {
        let mut beats = self.cancel.beats();
        let mut heard = 0;
        asked.push(self.ask(scope, 0, replies));
        loop {
            if self.cancel.is_cancelled() {
                let _ = out.send(Err(ModelError::Cancelled));
                return None;
            }
            let now = self.model.now_ms();
            let reply = incoming.recv_timeout(LOOK_EVERY);
            let beaten = self.cancel.beats();
            if reply.is_ok() || beaten != beats {
                (beats, heard) = (beaten, now);
            }
            if let Ok((id, event)) = reply {
                let request = &mut asked[id];
                match event {
                    Some(Ok(event)) => {
                        let answers = is_answer(&event);
                        request.held.push(event);
                        if answers {
                            return Some(id);
                        }
                    }
                    Some(Err(error)) => request.ended = Some(Err(error)),
                    None => {
                        request.ended.get_or_insert(Ok(()));
                    }
                }
            }
            // One that waits to try again is not silent: the provider answered it.
            let silent = asked[0]
                .tries
                .out_since()
                .is_some_and(|since| now.saturating_sub(since.max(heard)) >= SILENT_MS);
            let over = match &asked[0].ended {
                None => {
                    if silent && asked.len() == 1 {
                        self.report("silent_chat_second_attempt", Level::Info, |event| event);
                        asked.push(self.ask(scope, 1, replies));
                    }
                    false
                }
                // Asking again doesn't fix it, so the turn deals with it, as it does alone.
                Some(Err(error)) if !is_retryable(error) => true,
                // The second may still answer, but a silent one isn't waited for.
                Some(_) => {
                    asked.iter().all(|request| request.ended.is_some())
                        || now.saturating_sub(heard) >= SILENT_MS
                }
            };
            if over {
                return Some(0);
            }
        }
    }

    fn relay(
        &self,
        winner: usize,
        request: &mut Asked<'_>,
        incoming: &mpsc::Receiver<Reply>,
        out: &Out,
    ) {
        for event in request.held.drain(..) {
            let _ = out.send(Ok(event));
        }
        if let Some(ended) = request.ended.take() {
            if let Err(error) = ended {
                let _ = out.send(Err(error));
            }
            return;
        }
        loop {
            if self.cancel.is_cancelled() {
                let _ = out.send(Err(ModelError::Cancelled));
                return;
            }
            match incoming.recv_timeout(LOOK_EVERY) {
                Ok((id, event)) if id == winner => match event {
                    Some(event) => {
                        let _ = out.send(event);
                    }
                    None => return,
                },
                _ => {}
            }
        }
    }

    fn report(
        &self,
        name: &str,
        level: Level,
        with: impl FnOnce(TelemetryEvent) -> TelemetryEvent,
    ) {
        let event = TelemetryEvent::new("providers", name, level, self.model.now_ms())
            .attr("session_id", self.session.as_str())
            .attr("model", self.request.model.as_str());
        self.model.emit(with(event));
    }

    fn dropped(&self, id: usize, spent: &Spent) {
        self.report("silent_chat_discarded_usage", Level::Warn, |event| {
            event
                .attr("attempt", id + 1)
                .attr("input_tokens", spent.usage.input_tokens)
                .attr("output_tokens", spent.usage.output_tokens)
                .attr("cache_read_tokens", spent.usage.cache_read_tokens)
                .attr("cache_write_tokens", spent.usage.cache_write_tokens)
                .attr("usage_complete", spent.complete)
        });
    }
}

/// Whether `event` is part of an answer: words or a tool call, not thinking or a bare ending.
fn is_answer(event: &ModelEvent) -> bool {
    match event {
        ModelEvent::TextDelta(text) => !text.trim().is_empty(),
        ModelEvent::Block(block) => !matches!(
            block,
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
        ),
        ModelEvent::ThinkingDelta(_) | ModelEvent::Usage(_) | ModelEvent::Stop(_) => false,
    }
}

struct Answer {
    received: mpsc::Receiver<Result<ModelEvent, ModelError>>,
    cancel: CancelToken,
    ended: bool,
}

impl Iterator for Answer {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        let event = if self.cancel.is_cancelled() {
            Some(Err(ModelError::Cancelled))
        } else {
            self.received.recv().ok()
        };
        self.ended = !matches!(event, Some(Ok(_)));
        event
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
