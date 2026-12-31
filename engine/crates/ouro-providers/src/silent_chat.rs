//! A chat's request that hears nothing back is asked once more beside itself, and the first of
//! the two to answer is the answer: from its first words on, the other is dropped. The first
//! request goes as it would alone, its retries included. If it ends before either has answered, the
//! second may still answer. When neither does, the turn gets a policy's refusal of either, or what
//! the first came to, or what the second did if only that is something the turn can mend itself. It
//! gets the first's end at once when the second could only come to the same, or when asking anew is
//! sooner than waiting.

use crate::retry::{RetryingExecutor, Tries};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    AnsweredBy, BackupTeller, CancelToken, ContentBlock, ModelError, ModelEvent, ModelRequest,
    ModelStream, OnBackup, Reached, StandIn, StopReason, Usage,
};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{Builder, Scope, ScopedJoinHandle};
use std::time::Duration;

// 30 s: Ari chose it in #4823 (2026-12-28), so that a chat needn't wait out a silent request's
// 300 s read timeout. A product choice, not a measured percentile.
const SILENT_MS: u64 = 30_000;
// 10 ms: how soon silence and a cancelled turn are seen; a guess nobody can feel, not a limit.
const LOOK_EVERY: Duration = Duration::from_millis(10);

/// What one request sent, or that it ended.
type Reply = (usize, Option<Result<ModelEvent, ModelError>>);
type Out = mpsc::Sender<Result<ModelEvent, ModelError>>;

/// How a request ended.
#[derive(Default)]
struct Ended {
    failed: bool,
    /// Whether the response said all it used and came to its end.
    complete: bool,
}

/// One request's [`OnBackup`]. Which model answered it is told only once it is picked: a dropped
/// request can end with a whole answer too, and nobody gets that one.
struct Credit {
    turn: BackupTeller,
    cancel: CancelToken,
    /// What to tell when it is picked. `None` from then on.
    held: Mutex<Option<Vec<(String, AnsweredBy)>>>,
}

impl Credit {
    fn picked(&self) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        for (main, by) in held.take().into_iter().flatten() {
            self.turn.0.answered(&main, by);
        }
    }
}

impl OnBackup for Credit {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        self.turn.0.standing_in(stand_in)
    }

    fn answered(&self, main: &str, by: AnsweredBy) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match held.as_mut() {
            Some(held) => held.push((main.into(), by)),
            None if self.cancel.is_cancelled() => {}
            None => self.turn.0.answered(main, by),
        }
    }

    fn answer_ended(&self, reached: Reached) {
        self.turn.0.answer_ended(reached);
    }
}

struct Asked<'scope> {
    cancel: CancelToken,
    credit: Option<Arc<Credit>>,
    tries: Arc<Tries>,
    worker: ScopedJoinHandle<'scope, Ended>,
    /// What came before any of the answer did, such as thinking.
    held: Vec<ModelEvent>,
    /// How it ended when it did so before it was picked.
    ended: Option<Result<(), ModelError>>,
}

struct Race {
    model: RetryingExecutor,
    request: ModelRequest,
    session: String,
    cancel: CancelToken,
    threads: Threads,
}

/// Makes the thread for the race, or for one of its requests.
type Threads = fn(name: &str) -> Builder;

pub(crate) fn start(
    model: &RetryingExecutor,
    request: &ModelRequest,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    start_on(model, request, cancel, |name| {
        Builder::new().name(name.into())
    })
}

fn start_on(
    model: &RetryingExecutor,
    request: &ModelRequest,
    cancel: &CancelToken,
    threads: Threads,
) -> Result<ModelStream, ModelError> {
    let mut request = request.clone();
    let session = request.silent_chat.take().unwrap_or_default();
    let race = Arc::new(Race {
        model: model.clone(),
        request,
        session,
        cancel: cancel.child(),
        threads,
    });
    let (out, received) = mpsc::channel();
    let running = Arc::clone(&race);
    // It outlives the turn while a dropped request's read is still blocked.
    match threads("ouro-chat-race").spawn(move || running.run(out)) {
        Ok(_) => Ok(Box::new(Answer {
            received,
            cancel: race.cancel.clone(),
            ended: false,
        })),
        Err(error) => {
            race.no_thread(&error);
            race.model.stream(&race.request, cancel, Arc::default())
        }
    }
}

impl Race {
    fn run(&self, out: Out) {
        std::thread::scope(|scope| {
            let (replies, incoming) = mpsc::channel();
            let first = match self.ask(scope, 0, &replies) {
                Ok(first) => first,
                Err(error) => {
                    self.no_thread(&error);
                    return self.alone(&out);
                }
            };
            let mut asked = vec![first];
            let winner = self.first_answer(scope, &replies, &incoming, &mut asked, &out);
            if let Some(winner) = winner {
                for (id, request) in asked.iter().enumerate() {
                    if id != winner {
                        request.cancel.cancel();
                    }
                }
                if let Some(credit) = &asked[winner].credit {
                    credit.picked();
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
                let Ok(ended) = request.worker.join() else {
                    continue;
                };
                if twice && winner != Some(id) {
                    self.dropped(id, &request.cancel, &ended);
                }
            }
        });
    }

    /// The request on this thread, when it can't have one of its own.
    fn alone(&self, out: &Out) {
        match self
            .model
            .stream(&self.request, &self.cancel, Arc::default())
        {
            Ok(stream) => stream.for_each(|event| {
                let _ = out.send(event);
            }),
            Err(error) => {
                let _ = out.send(Err(error));
            }
        }
    }

    fn no_thread(&self, error: &std::io::Error) {
        self.report("silent_chat_attempt_error", Level::Error, |event| {
            event.attr("error", format!("no thread: {error}"))
        });
    }

    fn ask<'scope, 'env>(
        &'env self,
        scope: &'scope Scope<'scope, 'env>,
        id: usize,
        replies: &mpsc::Sender<Reply>,
    ) -> std::io::Result<Asked<'scope>> {
        let cancel = self.cancel.child();
        let tries = Arc::new(Tries::default());
        let mut request = self.request.clone();
        request.beside_another = id > 0;
        let credit = request.on_backup.take().map(|turn| {
            Arc::new(Credit {
                turn,
                cancel: cancel.clone(),
                held: Mutex::new(Some(Vec::new())),
            })
        });
        request.on_backup = credit.clone().map(|credit| BackupTeller(credit));
        let worker = {
            let (cancel, tries, replies) = (cancel.clone(), Arc::clone(&tries), replies.clone());
            let work = move || {
                let mut ended = Ended::default();
                let ran = ouro_core::panics::catch(|| {
                    let stream = match self.model.stream(&request, &cancel, tries) {
                        Ok(stream) => stream,
                        Err(error) => Box::new(std::iter::once(Err(error))),
                    };
                    let (mut reported, mut stopped) = (false, false);
                    for event in stream {
                        match &event {
                            Ok(ModelEvent::Usage(usage)) => {
                                cancel.model_worked(*usage);
                                reported = true;
                            }
                            Ok(event) => {
                                cancel.model_worked(Usage::default());
                                stopped |= matches!(event, ModelEvent::Stop(_));
                            }
                            Err(_) => ended.failed = true,
                        }
                        let _ = replies.send((id, Some(event)));
                        if ended.failed {
                            break;
                        }
                    }
                    ended.complete = reported && stopped && !ended.failed;
                });
                if let Err(error) = ran {
                    ended.failed = true;
                    self.report("silent_chat_attempt_error", Level::Error, |event| {
                        event.attr("error", error)
                    });
                    let error = ModelError::Unavailable("chat request worker panicked".into());
                    let _ = replies.send((id, Some(Err(error))));
                }
                let _ = replies.send((id, None));
                ended
            };
            (self.threads)("ouro-chat-request").spawn_scoped(scope, work)?
        };
        Ok(Asked {
            cancel,
            credit,
            tries,
            worker,
            held: Vec::new(),
            ended: None,
        })
    }

    /// Which request's response the turn gets, asking a second time after a silence. `None` once
    /// the turn is cancelled.
    fn first_answer<'scope, 'env>(
        &'env self,
        scope: &'scope Scope<'scope, 'env>,
        replies: &mpsc::Sender<Reply>,
        incoming: &mpsc::Receiver<Reply>,
        asked: &mut Vec<Asked<'scope>>,
        out: &Out,
    ) -> Option<usize> {
        let mut times = self.cancel.times_heard();
        let mut heard = 0;
        let mut again = true;
        loop {
            if self.cancel.is_cancelled() {
                let _ = out.send(Err(ModelError::Cancelled));
                return None;
            }
            let now = self.model.now_ms();
            let reply = incoming.recv_timeout(LOOK_EVERY);
            let times_now = self.cancel.times_heard();
            // A request's end says nothing about the other one.
            if matches!(reply, Ok((_, Some(Ok(_))))) || times_now != times {
                (times, heard) = (times_now, now);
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
            let is_silent = |since: u64| now.saturating_sub(since.max(heard)) >= SILENT_MS;
            if let Some(ended) = &asked[0].ended {
                let Some(second) = asked.get(1) else {
                    return Some(0);
                };
                if second.ended.is_some() {
                    return Some(self.which_end(&asked[0], second));
                }
                let second_may_answer = if self.can_mend(&asked[0]) {
                    let quiet = second.tries.unanswered_since().is_some_and(is_silent);
                    ended.is_ok() && !quiet && !second.tries.is_put_off()
                } else {
                    // However quiet it is: nothing else can still answer the person.
                    !matches!(
                        ended,
                        Err(ModelError::Cancelled | ModelError::SignInMissing { .. })
                    )
                };
                if !second_may_answer {
                    return Some(0);
                }
            }
            // One that waits to try again after a refusal is not silent: a provider answered it.
            if again && asked[0].tries.unanswered_since().is_some_and(is_silent) {
                again = false;
                match self.ask(scope, 1, replies) {
                    Ok(second) => {
                        self.report("silent_chat_second_attempt", Level::Info, |event| event);
                        asked.push(second);
                    }
                    Err(error) => self.no_thread(&error),
                }
            }
        }
    }

    /// Whether the turn mends a request that ended this way by itself: it asks again after most
    /// responses with no answer, changes a request that was too long or that the provider can't
    /// read, and hands one that was blocked to an older model, once and as it is.
    fn can_mend(&self, request: &Asked<'_>) -> bool {
        let ends_turn = self.request.ends_turn;
        match &request.ended {
            Some(Err(ModelError::ContextOverflow(_) | ModelError::InvalidRequest(_))) => {
                !self.request.is_handed_over()
            }
            Some(Err(ModelError::RefusedForNow { .. })) => self.request.fallback.is_none(),
            Some(Err(_)) => false,
            _ if request
                .held
                .contains(&ModelEvent::Stop(StopReason::MaxTokens)) =>
            {
                !ends_turn.cut_off
            }
            _ => !ends_turn.blank,
        }
    }

    /// Whose end the turn gets when neither answered. Nothing gets around a policy's refusal.
    fn which_end(&self, first: &Asked<'_>, second: &Asked<'_>) -> usize {
        let refused = |asked: &Asked<'_>| match asked.ended {
            Some(Err(ModelError::Refused(_))) => true,
            Some(Err(ModelError::RefusedForNow { .. })) => !self.can_mend(asked),
            _ => false,
        };
        usize::from(
            !refused(first) && (refused(second) || !self.can_mend(first) && self.can_mend(second)),
        )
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
            .attr("model", self.request.asked_model());
        self.model.emit(with(event));
    }

    /// Records what each model used for a request nobody took the answer of. More than one did
    /// only when a fallback took over from it.
    fn dropped(&self, id: usize, request: &CancelToken, ended: &Ended) {
        let work = request.model_work();
        let last = work.len().saturating_sub(1);
        for (nth, work) in work.iter().enumerate() {
            let complete = ended.complete && nth == last && !work.broke_off;
            self.report("silent_chat_discarded_usage", Level::Warn, |event| {
                event
                    .attr("model", work.model.as_str())
                    .attr("attempt", id + 1)
                    .attr("input_tokens", work.usage.input_tokens)
                    .attr("output_tokens", work.usage.output_tokens)
                    .attr("cache_read_tokens", work.usage.cache_read_tokens)
                    .attr("cache_write_tokens", work.usage.cache_write_tokens)
                    .attr("usage_complete", complete)
            });
        }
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

#[cfg(test)]
mod no_thread_tests {
    use super::*;
    use crate::{RecordingSleeper, RetryPolicy};
    use ouro_core::telemetry::MemorySink;
    use ouro_core::{ManualClock, ModelExecutor, SeqRng, StopReason, collect_response};

    /// Answers once its test lets it.
    struct Slow(std::sync::Mutex<mpsc::Receiver<()>>);

    impl ModelExecutor for Slow {
        fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let answer = self.0.lock().map(|answer| answer.recv());
            assert!(matches!(answer, Ok(Ok(()))));
            let events = [
                ModelEvent::TextDelta("one answer".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ];
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    /// No system has this much memory for a stack, so the thread can't start.
    fn unstartable() -> Builder {
        Builder::new().stack_size(1 << 62)
    }

    fn no_race(_: &str) -> Builder {
        unstartable()
    }

    fn no_request(name: &str) -> Builder {
        if name == "ouro-chat-race" {
            Builder::new()
        } else {
            unstartable()
        }
    }

    fn no_second(name: &str) -> Builder {
        thread_local!(static ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        // Both requests are started by the race's own thread.
        if name == "ouro-chat-request" && ASKED.replace(true) {
            unstartable()
        } else {
            Builder::new()
        }
    }

    #[test]
    fn a_chat_still_gets_its_answer_when_a_thread_cannot_start() {
        for (threads, waits) in [
            (no_race as Threads, false),
            (no_request, false),
            (no_second, true),
        ] {
            let (answer, ready) = mpsc::channel();
            let clock = Arc::new(ManualClock::new(0));
            let sink = Arc::new(MemorySink::default());
            let model = RetryingExecutor::new(
                Arc::new(Slow(std::sync::Mutex::new(ready))),
                RetryPolicy::default(),
                clock.clone(),
                Arc::new(SeqRng::default()),
                Arc::new(RecordingSleeper::new()),
                sink.clone(),
            );
            let mut request = ModelRequest::new("outward", "synthetic", vec![]);
            request.silent_chat = Some("synthetic-chat".into());
            let told = |sink: &MemorySink| {
                let names = sink.names();
                names
                    .iter()
                    .filter(|n| *n == "silent_chat_attempt_error")
                    .count()
            };
            if !waits {
                assert!(answer.send(()).is_ok());
            }
            let stream = start_on(&model, &request, &CancelToken::new(), threads);
            if waits {
                // The first try is asked at 0 once its thread runs; only then is it silent.
                for _ in 0..500 {
                    clock.advance(SILENT_MS);
                    if told(&sink) > 0 {
                        break;
                    }
                    std::thread::sleep(LOOK_EVERY);
                }
                assert!(answer.send(()).is_ok());
            }
            let answered = stream.and_then(collect_response);
            assert_eq!(answered.map(|a| a.text()), Ok("one answer".into()));
            assert_eq!(told(&sink), 1);
        }
    }
}
