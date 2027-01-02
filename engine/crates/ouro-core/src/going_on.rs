//! A request to the model that goes on while the turn does something else: the one that had said
//! nothing yet when a first word became due ([`crate::waiting`]).

use crate::exec::{
    BackupTeller, CancelToken, Credit, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason,
};
use crate::message::ContentBlock;
use crate::telemetry::Turn;
use std::cell::{Cell, RefCell};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, Scope};
use std::time::{Duration, Instant};

type Event = Result<ModelEvent, ModelError>;

/// Whether `event` is words or a call, so the model has begun to answer.
pub(crate) fn begins(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::TextDelta(_) | ModelEvent::Block(ContentBlock::ToolUse { .. })
    )
}

/// What became of such a request, which its thread may know before the turn comes to read it.
pub(crate) struct Became {
    asked: Instant,
    how: Mutex<Option<(&'static str, Instant)>>,
}

impl Became {
    fn known(&self) -> MutexGuard<'_, Option<(&'static str, Instant)>> {
        self.how.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The first thing noted stands.
    fn note(&self, how: &'static str) {
        self.known().get_or_insert_with(|| (how, Instant::now()));
    }

    /// It had begun to answer, and all it said was that it has nothing to say.
    pub(crate) fn rested(&self) {
        if let Some((how @ "first_request_answered", _)) = self.known().as_mut() {
            *how = "first_request_rested";
        }
    }

    /// It may have begun to answer, and this is `how` that ended.
    fn instead(&self, how: &'static str) {
        let mut known = self.known();
        if known.is_none_or(|(was, _)| was == "first_request_answered") {
            *known = Some((how, Instant::now()));
        }
    }

    /// Its two rows: what each says, and when that was.
    pub(crate) fn rows(&self) -> impl Iterator<Item = (&'static str, Instant)> {
        let asked = ("first_request_asked", self.asked);
        [Some(asked), *self.known()].into_iter().flatten()
    }
}

fn how_it_ends(event: &Event) -> Option<&'static str> {
    match event {
        Ok(ModelEvent::Stop(StopReason::Other(code))) if ModelError::refusal(code).is_some() => {
            Some("first_request_stopped")
        }
        Ok(_) => None,
        Err(ModelError::Refused(_) | ModelError::RefusedForNow { .. }) => {
            Some("first_request_stopped")
        }
        Err(_) => Some("first_request_failed"),
    }
}

/// Dropped, it is given up on.
pub(crate) struct Running {
    rest: Rest,
    /// What came before any of the answer did, such as thinking.
    held: Vec<Event>,
    /// Whether the word they got meanwhile said that the answer is still to come.
    pub(crate) promised: bool,
    /// Which model answered it, told once the turn takes that answer: a word may go out before.
    credit: Option<Arc<Credit>>,
}

/// How long the turn listens to a request that says nothing, each while that matters.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Until {
    /// When a word is due beside it, or too late if it is one itself.
    pub(crate) word: Option<Instant>,
    /// How long its provider may send nothing until somebody is to hear that the model is stuck,
    /// also once it was asked a second time.
    pub(crate) stuck: Option<Duration>,
}

impl Until {
    pub(crate) fn ever(self) -> bool {
        self.word.is_some() || self.stuck.is_some()
    }

    fn next(self, request: &CancelToken) -> Option<Instant> {
        let word = self.word.filter(|_| request.is_silent());
        let stuck = (self.stuck).and_then(|after| Some(request.quiet_since()? + after));
        word.into_iter().chain(stuck).min()
    }
}

/// What it still says. Dropped, it ends.
struct Rest {
    cancel: CancelToken,
    events: Receiver<Event>,
    became: Arc<Became>,
    /// Why it is given up on, if it is before it ended.
    let_go: &'static str,
}

pub(crate) enum Heard {
    Answer(Result<ModelStream, ModelError>),
    /// It has said nothing yet, and goes on.
    Silence(Running),
}

impl Running {
    /// Asks `request` under `cancel`, which is its own, and [hears](Self::hear) it `until` then.
    /// `text_goes_out` says whether they get what it writes without a call.
    pub(crate) fn ask<'scope>(
        scope: &'scope Scope<'scope, '_>,
        model: &'scope dyn ModelExecutor,
        request: &ModelRequest,
        cancel: CancelToken,
        until: Until,
        text_goes_out: bool,
    ) -> Heard {
        let (out, events) = channel();
        let (mut asks, token) = (request.clone(), cancel.clone());
        let credit = asks.on_backup.take();
        let credit = credit.map(|turn| Credit::held(turn, cancel.clone()));
        asks.on_backup = credit.clone().map(|credit| BackupTeller(credit));
        let turn = Turn::current();
        let became = Arc::new(Became {
            asked: Instant::now(),
            how: Mutex::default(),
        });
        let knows = Arc::clone(&became);
        let work = move || {
            let _turn = Turn::enter(turn);
            // What it says once it is given up on isn't how it ended.
            let wanted = || !token.is_cancelled();
            let (wrote, called) = (RefCell::new(String::new()), Cell::new(false));
            let send = |event: Event| {
                let began = event.as_ref().is_ok_and(begins);
                // The word beside it is let go at once, not when the turn next looks here.
                if began {
                    token.begin();
                }
                if began && wanted() {
                    knows.note("first_request_answered");
                }
                match &event {
                    Ok(ModelEvent::TextDelta(text)) => wrote.borrow_mut().push_str(text),
                    Ok(ModelEvent::Block(block)) => {
                        // A label also goes where a block follows it.
                        let kept = crate::copied_label::without(&wrote.borrow()).len();
                        wrote.borrow_mut().truncate(kept); // unseen: a copy that only tells whether this is an answer
                        called.set(called.get() || matches!(block, ContentBlock::ToolUse { .. }));
                    }
                    // Some providers end a reply with calls in it this way too.
                    Ok(ModelEvent::Stop(StopReason::EndTurn))
                        if text_goes_out
                            && !called.get()
                            && !crate::is_silent_reply(crate::copied_label::without(
                                &wrote.borrow(),
                            )) =>
                    {
                        token.answered();
                    }
                    _ => {}
                }
                if let Some(how) = how_it_ends(&event).filter(|_| wanted()) {
                    knows.instead(how);
                }
                // Nor does a word wait for the turn to find that another model takes over.
                let blocked = |error: &ModelError| {
                    matches!(error, ModelError::RefusedForNow { .. })
                        || asks.is_handed_over() && error.passes_over_a_stand_in()
                };
                if event.as_ref().is_err_and(blocked) {
                    token.handed_over();
                }
                let _ = out.send(event);
            };
            let ran = crate::panics::catch(|| match model.complete(&asks, &token) {
                Ok(stream) => stream.for_each(&send),
                Err(error) => send(Err(error)),
            });
            if let Err(why) = ran {
                let why = format!("the request panicked: {why}");
                send(Err(ModelError::Unavailable(why)));
            }
            if wanted() {
                knows.note("first_request_said_nothing");
            }
            // The turn may take it up much later.
            token.done();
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
            rest: Rest {
                cancel,
                events,
                became,
                let_go: "first_request_let_go_turn_went_on",
            },
            held: Vec::new(),
            promised: false,
            credit,
        };
        running.hear(until)
    }

    pub(crate) fn became(&self) -> Arc<Became> {
        Arc::clone(&self.rest.became)
    }

    /// The turn goes on without it, and `why`, once it is dropped.
    pub(crate) fn let_go(&mut self, why: &'static str) {
        self.rest.let_go = why;
    }

    /// Whether its provider has refused it as invalid. Only for one that is let go: that takes
    /// what it said.
    pub(crate) fn was_invalid(&self) -> bool {
        let refused = |event| matches!(event, Ok(Err(ModelError::InvalidRequest(_))));
        self.held.is_empty() && refused(self.rest.events.try_recv())
    }

    pub(crate) fn cancel(&self) -> &CancelToken {
        &self.rest.cancel
    }

    /// They were told that its answer is still to come.
    pub(crate) fn promise(mut self) -> Self {
        self.promised = true;
        self
    }

    /// The turn goes on with its answer.
    fn taken(&self) {
        // A word is taken once it is all there: until then the request beside it may not end it.
        if !self.rest.cancel.is_word() {
            self.rest.cancel.take();
        }
        if let Some(credit) = &self.credit {
            credit.picked();
        }
    }

    /// Its answer once that begins, or silence when there is none by `until`.
    pub(crate) fn hear(mut self, until: Until) -> Heard {
        loop {
            // A call that has begun to be written isn't silence.
            let event = match until.next(&self.rest.cancel) {
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    match self.rest.events.recv_timeout(left) {
                        Err(RecvTimeoutError::Timeout)
                            if (until.next(&self.rest.cancel))
                                .is_some_and(|next| next <= Instant::now()) =>
                        {
                            return Heard::Silence(self);
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        heard => heard.ok(),
                    }
                }
                None => self.rest.events.recv().ok(),
            };
            match event {
                Some(Err(error)) if self.held.is_empty() => {
                    self.taken();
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
            self.taken();
            return Heard::Answer(Ok(Box::new(self.held.into_iter().chain(self.rest))));
        }
    }
}

impl Iterator for Rest {
    type Item = Event;

    fn next(&mut self) -> Option<Event> {
        self.events.recv().ok()
    }
}

impl Drop for Rest {
    fn drop(&mut self) {
        // The turn ends a word itself, once it has taken it.
        if !self.cancel.is_word() {
            self.cancel.cancel();
        }
        self.became.note(self.let_go);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model that thinks for long without a word still sends something now and then.
    #[test]
    fn who_is_told_that_it_is_stuck_hears_so_only_once_its_provider_is_quiet_that_long() {
        let request = CancelToken::new().first_request();
        let until = Until {
            word: None,
            stuck: Some(Duration::from_secs(30)),
        };
        let first = until.next(&request).unwrap();
        while Instant::now() + Duration::from_secs(30) <= first {}
        request.heard();
        assert!(until.next(&request).unwrap() > first);
        assert!(request.begin());
        assert_eq!(until.next(&request), None);
    }

    /// Some providers refuse in the reason an answer stopped.
    #[test]
    fn a_refusal_is_a_block_wherever_it_is_said() {
        let stop = |code: &str| Ok(ModelEvent::Stop(StopReason::Other(code.into())));
        let refused = ModelError::Refused("refusal".into());
        for event in [stop("refusal"), Err(refused)] {
            assert_eq!(how_it_ends(&event), Some("first_request_stopped"));
        }
        assert_eq!(how_it_ends(&stop("paused")), None);
    }
}
