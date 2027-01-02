//! A request to the model that goes on while the turn does something else: the one that had said
//! nothing yet when a first word became due, and the one for that word ([`crate::waiting`]).
//! Each has a thread, which only passes on what it hears. The turn reads both and decides.

use crate::exec::{
    BackupTeller, CancelToken, Credit, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall,
};
use crate::message::ContentBlock;
use crate::telemetry::Turn;
use crate::turn::Early;
use crate::waiting::Waiting;
use std::cell::RefCell;
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, channel, sync_channel,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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

/// Whether what such a request says reaches the person who waits, so that they need no word.
pub(crate) struct Reach {
    waiting: Option<Waiting>,
    /// Whether they get what it writes without a call.
    text_goes_out: bool,
    /// Whether they read that while it is being written.
    live: bool,
    wrote: String,
    called: bool,
}

impl Reach {
    pub(crate) fn new(waiting: Option<Waiting>, text_goes_out: bool, live: bool) -> Self {
        Self {
            waiting,
            text_goes_out,
            live,
            wrote: String::new(),
            called: false,
        }
    }

    /// Whether it is known by this next `event` that it reaches them.
    fn known_by(&mut self, event: &ModelEvent) -> bool {
        match event {
            ModelEvent::TextDelta(text) => {
                self.wrote.push_str(text);
                self.live && !crate::may_become_silent(crate::copied_label::shown(&self.wrote))
            }
            ModelEvent::Block(block) => {
                // A label also goes where a block follows it.
                let kept = crate::copied_label::without(&self.wrote).len();
                self.wrote.truncate(kept); // unseen: a copy that only tells whether this reaches them
                self.called |= matches!(block, ContentBlock::ToolUse { .. });
                (self.waiting.as_ref()).is_some_and(|waiting| waiting.is_sent_by(block))
            }
            // Some providers end a reply with calls in it this way too.
            ModelEvent::Stop(StopReason::EndTurn) => {
                let said = crate::copied_label::without(&self.wrote);
                self.text_goes_out && !self.called && !crate::is_silent_reply(said)
            }
            _ => false,
        }
    }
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

/// Wakes a turn that waits on more than one of these at once.
pub(crate) struct Bell {
    ringer: Ringer,
    rung: Receiver<()>,
}

/// Rings it. One ring is enough, however much happened since the turn last looked.
#[derive(Clone)]
pub(crate) struct Ringer(SyncSender<()>);

impl Bell {
    pub(crate) fn new() -> Self {
        let (ring, rung) = sync_channel(1);
        let ringer = Ringer(ring);
        Self { ringer, rung }
    }

    pub(crate) fn ringer(&self) -> Ringer {
        self.ringer.clone()
    }

    /// Waits until something happens, or `until` then.
    pub(crate) fn wait(&self, until: Option<Instant>) {
        match until {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                let _ = self.rung.recv_timeout(left);
            }
            None => {
                let _ = self.rung.recv();
            }
        }
    }
}

/// What a thread hears or finds. It rings with each piece, and once there is no more.
pub(crate) struct Out<T> {
    out: Option<Sender<T>>,
    ringer: Ringer,
}

impl<T> Out<T> {
    pub(crate) fn new(ringer: Ringer) -> (Self, Receiver<T>) {
        let (out, heard) = channel();
        let out = Some(out);
        (Self { out, ringer }, heard)
    }

    pub(crate) fn send(&self, piece: T) {
        if let Some(out) = &self.out {
            let _ = out.send(piece);
        }
        let _ = self.ringer.0.try_send(());
    }
}

impl<T> Drop for Out<T> {
    fn drop(&mut self) {
        // Ended first, so that whoever the ring wakes sees that.
        drop(self.out.take());
        let _ = self.ringer.0.try_send(());
    }
}

/// The look-ups an answer asks for, made while it waits for a word. Dropped, they are stopped.
pub(crate) struct Ahead {
    cancel: CancelToken,
    found: Receiver<Early>,
    made: Vec<Early>,
    over: bool,
}

impl Ahead {
    /// What `found` brings, of calls made under `cancel`.
    pub(crate) fn new(cancel: CancelToken, found: Receiver<Early>) -> Self {
        Self {
            cancel,
            found,
            made: Vec::new(),
            over: false,
        }
    }

    /// What is back by now, and whether that is all there will be.
    pub(crate) fn look(&mut self) -> (&[Early], bool) {
        while !self.over {
            match self.found.try_recv() {
                Ok(early) => self.made.push(early),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.over = true,
            }
        }
        (&self.made, self.over)
    }

    /// Waits for all of it.
    pub(crate) fn all(mut self) -> Vec<Early> {
        let mut made = std::mem::take(&mut self.made);
        made.extend(self.found.iter());
        made
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Dropped, it is given up on.
pub(crate) struct Running {
    rest: Rest,
    /// What the turn has heard of it and not read yet.
    held: Vec<Event>,
    /// Whether its answer has begun, or it failed.
    ready: bool,
    /// When the turn saw that it had ended.
    ended: Option<Instant>,
    /// Its look-ups, when they were made before the turn went on with it.
    pub(crate) ahead: Option<Ahead>,
    /// Whether the word they got meanwhile said that the answer is still to come.
    pub(crate) promised: bool,
    /// Which model answered it, told once the turn takes that answer: a word may go out before.
    credit: Option<Arc<Credit>>,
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
    /// Asks `request` under `cancel`, which is its own. A word beside it is let go once what it says
    /// has `reach`.
    pub(crate) fn ask<'scope>(
        scope: &'scope Scope<'scope, '_>,
        model: &'scope dyn ModelExecutor,
        request: &ModelRequest,
        cancel: CancelToken,
        reach: Reach,
        ringer: Ringer,
    ) -> Self {
        let (out, events) = Out::new(ringer);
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
            let reach = RefCell::new(reach);
            let send = |event: Event| {
                let began = event.as_ref().is_ok_and(begins);
                if began {
                    token.begin();
                }
                // The word beside it is let go at once, not when the turn next looks here.
                if (event.as_ref()).is_ok_and(|event| reach.borrow_mut().known_by(event)) {
                    token.reaches_them();
                }
                if began && wanted() {
                    knows.note("first_request_answered");
                }
                if let Err(error) = &event
                    && (matches!(error, ModelError::RefusedForNow { .. })
                        || asks.is_handed_over() && error.passes_over_a_stand_in())
                {
                    token.handed_over();
                }
                if let Some(how) = how_it_ends(&event).filter(|_| wanted()) {
                    knows.instead(how);
                }
                out.send(event);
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
        let mut running = Self {
            rest: Rest {
                cancel,
                events,
                became,
                let_go: "first_request_let_go_turn_went_on",
            },
            held: Vec::new(),
            ready: false,
            ended: None,
            ahead: None,
            promised: false,
            credit,
        };
        if started.is_err() {
            // On this thread, then. Nothing can go on beside it.
            match model.complete(request, running.cancel()) {
                Ok(stream) => stream.for_each(|event| running.hold(event)),
                Err(error) => running.hold(Err(error)),
            }
            if running.ready {
                running.cancel().begin();
            }
            running.cancel().end();
        }
        running
    }

    fn hold(&mut self, event: Event) {
        self.ready |= event.as_ref().map_or(true, begins);
        self.held.push(event);
    }

    /// Takes in what it has said by now, without waiting for more.
    pub(crate) fn look(&mut self) {
        while self.ended.is_none() {
            match self.rest.events.try_recv() {
                Ok(event) => self.hold(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.ended = Some(Instant::now()),
            }
        }
    }

    /// Whether all of it is there. Its thread ends a moment after the last of it came.
    pub(crate) fn is_all_there(&self) -> bool {
        self.ended.is_some() || matches!(self.held.last(), Some(Ok(ModelEvent::Stop(_)) | Err(_)))
    }

    /// When the turn saw that it had ended, if it has.
    pub(crate) fn ended(&self) -> Option<Instant> {
        self.ended
    }

    /// Whether the turn can go on with this word. Mostly that is once it is all there, so that one
    /// which stops halfway holds nothing up. Where they read it `live`, one that can't open with
    /// [`MORE`](crate::waiting::MORE) any more may be the whole answer, and shows as it is written.
    pub(crate) fn lands(&self, live: bool) -> bool {
        let shows = || {
            let wrote = self.held.iter().filter_map(|event| match event {
                Ok(ModelEvent::TextDelta(text)) => Some(text.as_str()),
                _ => None,
            });
            let wrote: String = wrote.collect();
            let text = crate::copied_label::shown(&wrote);
            !crate::may_become_silent(text)
                && !crate::waiting::may_open_with_more(text)
                && crate::waiting::after_more(text).is_none()
        };
        self.is_all_there() || live && self.ready && shows()
    }

    /// The calls it wants made, once it has ended. None when it failed or was cut off.
    pub(crate) fn calls(&self) -> Vec<ToolCall> {
        let mut calls = Vec::new();
        for event in &self.held {
            match event {
                Ok(ModelEvent::Block(ContentBlock::ToolUse {
                    id, name, input, ..
                })) => calls.push(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                }),
                // Some providers end a reply with calls in it as they end any other.
                Ok(ModelEvent::Stop(StopReason::ToolUse | StopReason::EndTurn)) => {}
                Ok(ModelEvent::Stop(_)) | Err(_) => return Vec::new(),
                Ok(_) => {}
            }
        }
        calls
    }

    pub(crate) fn became(&self) -> Arc<Became> {
        Arc::clone(&self.rest.became)
    }

    /// Whether the provider has refused it as invalid by now.
    pub(crate) fn was_invalid(&mut self) -> bool {
        self.look();
        matches!(self.held.first(), Some(Err(ModelError::InvalidRequest(_))))
    }

    /// The turn goes on without it, and `why`, once it is dropped.
    pub(crate) fn let_go(&mut self, why: &'static str) {
        self.rest.let_go = why;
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

    /// Its answer, from the start.
    pub(crate) fn answer(mut self) -> Result<ModelStream, ModelError> {
        self.taken();
        if matches!(self.held.first(), Some(Err(_)))
            && let Err(error) = self.held.swap_remove(0)
        {
            return Err(error);
        }
        Ok(Box::new(self.held.into_iter().chain(self.rest)))
    }

    /// Its answer once that begins, or silence when there is none by `until`.
    pub(crate) fn hear(mut self, until: Option<Instant>) -> Heard {
        while !self.ready && self.ended.is_none() {
            // A call that has begun to be written isn't silence.
            let event = match until.filter(|_| self.rest.cancel.is_silent()) {
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    match self.rest.events.recv_timeout(left) {
                        Err(RecvTimeoutError::Timeout) if self.rest.cancel.is_silent() => {
                            return Heard::Silence(self);
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        heard => heard.ok(),
                    }
                }
                None => self.rest.events.recv().ok(),
            };
            match event {
                Some(event) => self.hold(event),
                None => self.ended = Some(Instant::now()),
            }
        }
        Heard::Answer(self.answer())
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
