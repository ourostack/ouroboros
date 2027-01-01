//! A request to the model that goes on while the turn does something else: the one that had said
//! nothing yet when a first word became due ([`crate::waiting`]).

use crate::exec::{CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream};
use crate::message::ContentBlock;
use crate::telemetry::Turn;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{Builder, Scope};
use std::time::Instant;

type Event = Result<ModelEvent, ModelError>;

/// Whether `event` is words or a call, so the model has begun to answer.
pub(crate) fn begins(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::TextDelta(_) | ModelEvent::Block(ContentBlock::ToolUse { .. })
    )
}

/// Dropped, it is given up on.
pub(crate) struct Running {
    pub(crate) cancel: CancelToken,
    events: Receiver<Event>,
    /// What came before any of the answer did, such as thinking.
    held: Vec<Event>,
    /// Whether the word they got meanwhile said that the answer is still to come.
    pub(crate) promised: bool,
}

pub(crate) enum Heard {
    Answer(Result<ModelStream, ModelError>),
    /// It has said nothing yet, and goes on.
    Silence(Running),
}

impl Running {
    /// Asks `request` under `cancel`, which is its own, and [hears](Self::hear) it `until` then.
    pub(crate) fn ask<'scope>(
        scope: &'scope Scope<'scope, '_>,
        model: &'scope dyn ModelExecutor,
        request: &ModelRequest,
        cancel: CancelToken,
        until: Instant,
    ) -> Heard {
        let (out, events) = channel();
        let (asks, token) = (request.clone(), cancel.clone());
        let turn = Turn::current();
        let work = move || {
            let _turn = Turn::enter(turn);
            let asked = crate::panics::catch(|| match model.complete(&asks, &token) {
                Ok(stream) => stream.for_each(|event| {
                    // The word beside it is let go at once, not when the turn next looks here.
                    if event.as_ref().is_ok_and(begins) {
                        token.begin();
                    }
                    let _ = out.send(event);
                }),
                Err(error) => {
                    let _ = out.send(Err(error));
                }
            });
            if let Err(why) = asked {
                let why = format!("the request panicked: {why}");
                let _ = out.send(Err(ModelError::Unavailable(why)));
            }
            token.end();
        };
        let started = Builder::new()
            .name("ouro-model-request".into())
            .spawn_scoped(scope, work);
        if started.is_err() {
            // On this thread, then. Nothing can go on beside it.
            cancel.take();
            return Heard::Answer(model.complete(request, &cancel));
        }
        let running = Self {
            cancel,
            events,
            held: Vec::new(),
            promised: false,
        };
        running.hear(Some(until))
    }

    /// They were told that its answer is still to come.
    pub(crate) fn promise(mut self) -> Self {
        self.promised = true;
        self
    }

    /// Its answer once that begins, or silence when there is none by `until`.
    pub(crate) fn hear(mut self, until: Option<Instant>) -> Heard {
        loop {
            // A call that has begun to be written isn't silence.
            let event = match until.filter(|_| self.cancel.leaves_room()) {
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    match self.events.recv_timeout(left) {
                        Err(RecvTimeoutError::Timeout) if self.cancel.leaves_room() => {
                            return Heard::Silence(self);
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        heard => heard.ok(),
                    }
                }
                None => self.events.recv().ok(),
            };
            match event {
                Some(Err(error)) if self.held.is_empty() => {
                    self.cancel.take();
                    return Heard::Answer(Err(error));
                }
                Some(event) => {
                    let silent = event.as_ref().is_ok_and(|event| !begins(event));
                    self.held.push(event);
                    if silent {
                        continue;
                    }
                }
                None => {}
            }
            self.cancel.take();
            let held = std::mem::take(&mut self.held);
            return Heard::Answer(Ok(Box::new(held.into_iter().chain(self))));
        }
    }
}

impl Iterator for Running {
    type Item = Event;

    fn next(&mut self) -> Option<Event> {
        self.events.recv().ok()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
