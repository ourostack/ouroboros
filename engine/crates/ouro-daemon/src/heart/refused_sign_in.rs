//! Holds a turn whose provider refuses the agent's sign-in, until a model answers again.
//!
//! The wait is inside the turn, at the model call that was refused, so every kind of turn has it
//! and none of the turn's work is lost. Three things end it: the lane gets another credential or
//! another model, the model answers after all, or the turn or daemon is stopped.

use crate::credentials::{
    CredentialError, CredentialLookup, CredentialManager, CredentialSource, ResolvedCredential,
    SECOND_COPILOT, is_copilot, vault_unread,
};
use crate::heart::copies::Copies;
use crate::providers::{LOOK_AGAIN, LaneExecutorRegistry, LiveLanes, parse_lane_fallbacks};
use ouro_arc::ArcStore;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, NotYet,
    Usage,
};
use ouro_mind::LaneName;
use ouro_mind::bundle::BundleWatcher;
use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How often a waiting turn asks a model that refused it again, with nothing here changed. The
/// provider may have been wrong, and a fallback may be back.
// 60 s: lane lost-sign-in-never-stops-us, 2026-12-25, a guess: `ouro-v2 auth` ends the wait within
// seconds, so this only sets how late a turn hears of a change nobody told the daemon about.
pub(crate) const ASK_AGAIN: Duration = Duration::from_secs(60);

/// How soon a stop ends the wait.
const STOP_CHECK: Duration = Duration::from_millis(50);

/// What every waiting turn of the daemon looks at.
#[derive(Clone)]
pub(crate) struct SignIns {
    pub(crate) lanes: Arc<Mutex<Arc<LiveLanes>>>,
    pub(crate) registry: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    pub(crate) watcher: Arc<Mutex<BundleWatcher>>,
    pub(crate) lookup: Option<CredentialLookup>,
    pub(crate) handed_lanes: Option<Vec<LaneName>>,
    pub(crate) credentials: Arc<CredentialManager>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) sink: Arc<dyn TelemetrySink>,
    pub(crate) stopping: CancelToken,
    /// Cancelled once the daemon is about to be replaced: each turn leaves at the end of its step.
    pub(crate) leaving: CancelToken,
}

impl SignIns {
    fn live(&self) -> Arc<LiveLanes> {
        Arc::clone(&self.lanes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// A chain reports only one refusal, but any of its refused sign-ins could be repaired.
    fn refused_on(&self, lane: LaneName, provider: &str) -> BTreeSet<String> {
        let live = self.live();
        let mut names = BTreeSet::new();
        if !self.reads_stored(&live, lane) {
            return names;
        }
        let primary = live.agent.lane(lane).provider.iter().cloned();
        let others = parse_lane_fallbacks(&live.agent, lane);
        let refused = |name: &str| name == provider || self.credentials.refused(name);
        for name in primary.chain(others.into_iter().map(|target| target.provider)) {
            if refused(&name) || (is_copilot(&name) && refused(SECOND_COPILOT)) {
                if is_copilot(&name) {
                    names.insert(SECOND_COPILOT.to_string());
                }
                names.insert(name);
            }
        }
        names
    }

    fn tell_unread(&self, name: &str, error: &CredentialError) {
        let now = self.clock.now_ms();
        if self.credentials.unread_is_news(name, ASK_AGAIN, now) {
            self.sink.emit(
                TelemetryEvent::new("daemon", "sign_in_unread", Level::Warn, now)
                    .attr("credential", name)
                    .attr("why", self.credentials.redact(&error.to_string())),
            );
        }
    }
}

/// The journal entry of a turn that waits.
pub(crate) struct Waiter {
    pub(crate) arc: ArcStore,
    pub(crate) key: String,
    /// Set for a scheduled run, which another copy of the agent may take over meanwhile.
    pub(crate) copies: Option<Arc<Copies>>,
    pub(crate) began_ms: u64,
}

/// A model a lane moved to, and its name.
type Moved = Option<(Arc<dyn ModelExecutor>, String)>;

/// A turn's model, waited for while its provider refuses the sign-in.
pub(crate) struct WaitsForSignIn<M> {
    model: M,
    /// The lane's model when the turn started, as its requests name it.
    named: String,
    lane: LaneName,
    /// `None` outside the agent's daemon: a command says at once what is wrong.
    sign_ins: Option<SignIns>,
    waiter: Option<Waiter>,
    /// The model the lane moved to during a wait, for the rest of the turn.
    moved: Mutex<Moved>,
    left: AtomicBool,
}

/// A turn's looks at the credential store. Once it is stopped, nobody looks for it any more.
struct Looks<'a> {
    sign_ins: &'a SignIns,
    lane: LaneName,
    cancel: &'a CancelToken,
}

impl Drop for Looks<'_> {
    fn drop(&mut self) {
        if self.cancel.is_cancelled() || self.sign_ins.stopping.is_cancelled() {
            let now = self.sign_ins.clock.now_ms();
            LiveLanes::current(&self.sign_ins.lanes).looked(self.lane, None, now);
        }
    }
}

impl<'a, M> WaitsForSignIn<M>
where
    M: Deref<Target = dyn ModelExecutor + 'a>,
{
    pub(crate) fn new(
        model: M,
        named: &str,
        lane: LaneName,
        sign_ins: Option<SignIns>,
        waiter: Option<Waiter>,
    ) -> Self {
        Self {
            model,
            named: named.into(),
            lane,
            sign_ins,
            waiter,
            moved: Mutex::default(),
            left: AtomicBool::new(false),
        }
    }

    /// Whether the turn stopped waiting without an end of its own: the daemon stops, or another
    /// copy of the agent has the run. It is still to do, and nothing about it failed.
    pub(crate) fn left(&self) -> bool {
        self.left.load(Ordering::SeqCst)
    }

    fn moved(&self) -> Moved {
        let moved = self.moved.lock().unwrap_or_else(PoisonError::into_inner);
        moved.clone()
    }

    /// Which model a request asks ([`ModelExecutor::identity`]), with the lane `moved` like this.
    fn asks(&self, moved: &Moved) -> *const () {
        let model = moved.as_ref().map(|(model, _)| model.identity());
        model.unwrap_or_else(|| self.model.identity())
    }

    /// The `answer` of the model `asked`, once status knows what it says about the next one. That of
    /// a model the lane has left since says nothing.
    fn noted(
        &self,
        sign_ins: &SignIns,
        asked: &Moved,
        answer: Result<ModelStream, ModelError>,
    ) -> Result<ModelStream, ModelError> {
        let live = LiveLanes::current(&sign_ins.lanes);
        let on_it = |now: Arc<dyn ModelExecutor>| now.identity() == self.asks(asked);
        if !live.executor(self.lane).is_none_or(on_it) {
            return answer;
        }
        let now = sign_ins.clock.now_ms();
        // `complete` tells a model that can't be asked yet as refused.
        let unread = match (&answer, asked) {
            (Err(ModelError::SignInRefused { .. }), Some((model, _))) => model.not_yet(),
            _ => None,
        };
        if unread.is_some() {
            live.looked(self.lane, unread.as_ref(), now);
        } else if let Some(notes) = live.notes_of(self.lane) {
            let provider = live.agent.lane(self.lane).provider.as_deref();
            notes.heard(answer.as_ref().err(), provider.unwrap_or_default(), now);
        }
        answer
    }

    /// Takes up the lane's model, and says whether it is another than the one this request `asked`.
    /// A turn can have two requests waiting, and either may take it up first.
    fn move_on(&self, sign_ins: &SignIns, asked: &Moved) -> bool {
        let live = sign_ins.live();
        let mut moved = self.moved.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(now), Some(name)) =
            (live.executor(self.lane), &live.agent.lane(self.lane).model)
            && now.identity() != self.asks(&moved)
        {
            *moved = Some((self.model.hand_over(now), name.clone()));
        }
        self.asks(&moved) != self.asks(asked)
    }

    /// Waits until the model is worth asking again. The turn beats all the while, so nothing takes
    /// it for one that hangs.
    fn wait(
        &self,
        sign_ins: &SignIns,
        asked: &Moved,
        cancel: &CancelToken,
        provider: &str,
        refused_ms: u64,
    ) -> Result<(), ModelError> {
        let since = Instant::now();
        while !self.move_on(sign_ins, asked) {
            // A Mac that slept has waited too, and `since` stands still meanwhile.
            let elapsed = sign_ins.clock.now_ms().saturating_sub(refused_ms);
            if since.elapsed() >= ASK_AGAIN || Duration::from_millis(elapsed) >= ASK_AGAIN {
                self.refresh(sign_ins, asked, cancel, provider)?;
                self.move_on(sign_ins, asked);
                break;
            }
            self.pause(LOOK_AGAIN, sign_ins, cancel)?;
        }
        self.check_stop(sign_ins, cancel)
    }

    /// Takes up a sign-in that replaced a refused one. What this machine keeps is looked at first,
    /// and again while the vault answers, which may take it half a minute.
    fn refresh(
        &self,
        sign_ins: &SignIns,
        asked: &Moved,
        cancel: &CancelToken,
        provider: &str,
    ) -> Result<(), ModelError> {
        let names = sign_ins.refused_on(self.lane, provider);
        if names.is_empty() {
            return Ok(());
        }
        let here =
            |names: &BTreeSet<String>| self.look_here(sign_ins, asked, cancel, provider, names);
        let Some(not_kept) = here(&names)? else {
            return Ok(());
        };
        let mut looked = Instant::now();
        let now = sign_ins.clock.now_ms();
        let in_vault = |(name, as_of): (String, u64)| {
            let creds = &sign_ins.credentials;
            let look = creds.look_in_vault(&name, as_of, ASK_AGAIN, now)?;
            Some((name, as_of, look))
        };
        let mut looks: Vec<_> = not_kept.into_iter().filter_map(in_vault).collect();
        while !looks.is_empty() {
            let Some(done) = looks.iter().position(|(.., look)| look.answer().is_some()) else {
                self.pause(STOP_CHECK, sign_ins, cancel)?;
                if self.move_on(sign_ins, asked) {
                    return Ok(());
                }
                if looked.elapsed() >= LOOK_AGAIN {
                    if here(&names)?.is_none() {
                        return Ok(());
                    }
                    looked = Instant::now();
                }
                continue;
            };
            let (name, as_of, look) = looks.swap_remove(done);
            // One stored here while the vault answered is newer than what it said, and may be all
            // there is when it said nothing.
            let Some(not_kept) = here(&names)? else {
                return Ok(());
            };
            looked = Instant::now();
            let secret = match look.answer() {
                Some(Ok(Some(secret))) => secret,
                Some(Err(why)) => {
                    sign_ins.tell_unread(&name, &vault_unread(why.clone()));
                    continue;
                }
                _ => continue,
            };
            if !not_kept.iter().any(|(kept_none, _)| *kept_none == name) {
                continue;
            }
            let creds = &sign_ins.credentials;
            let found = creds.for_retry(&name, secret, CredentialSource::Vault);
            if self.take(
                sign_ins,
                asked,
                cancel,
                provider,
                vec![(name, as_of, found)],
            )? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Takes up what this machine keeps for `names`. `None` when the lane has another model to ask
    /// now; otherwise the names it keeps nothing for, with their `times_forgotten`.
    fn look_here(
        &self,
        sign_ins: &SignIns,
        asked: &Moved,
        cancel: &CancelToken,
        provider: &str,
        names: &BTreeSet<String>,
    ) -> Result<Option<Vec<(String, u64)>>, ModelError> {
        self.check_stop(sign_ins, cancel)?;
        // A cancelled turn or an explicit reload need not wait for a slow keychain. Only this turn,
        // never the reader, can install the result.
        let credentials = Arc::clone(&sign_ins.credentials);
        let stopped = sign_ins.stopping.clone();
        let cancelled = cancel.clone();
        let names = names.clone();
        let read = std::thread::spawn(move || {
            names
                .into_iter()
                .take_while(|_| !stopped.is_cancelled() && !cancelled.is_cancelled())
                .map(|name| {
                    let as_of = credentials.times_forgotten(&name);
                    // Bound a keychain helper to one existing poll interval.
                    let found = credentials.read_kept(&name, LOOK_AGAIN);
                    (name, as_of, found)
                })
                .collect::<Vec<_>>()
        });
        while !read.is_finished() {
            self.pause(STOP_CHECK, sign_ins, cancel)?;
            if self.move_on(sign_ins, asked) {
                return Ok(None);
            }
        }
        let readings = read
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let (mut kept, mut not_kept) = (Vec::new(), Vec::new());
        for (name, as_of, found) in readings {
            match found.transpose() {
                Some(found) => kept.push((name, as_of, found)),
                None => not_kept.push((name, as_of)),
            }
        }
        let taken = self.take(sign_ins, asked, cancel, provider, kept)?;
        Ok((!taken).then_some(not_kept))
    }

    /// Installs what was found, and says whether the lane has another model to ask now.
    fn take(
        &self,
        sign_ins: &SignIns,
        asked: &Moved,
        cancel: &CancelToken,
        provider: &str,
        readings: Vec<(String, u64, Result<ResolvedCredential, CredentialError>)>,
    ) -> Result<bool, ModelError> {
        let _watcher = sign_ins
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_stop(sign_ins, cancel)?;
        if self.move_on(sign_ins, asked) {
            return Ok(true);
        }
        let mut taken = false;
        for (name, as_of, result) in readings {
            match result {
                Ok(found) => {
                    // This turn was refused the first of these, whatever another turn heard since,
                    // and `up` is never given a second sign-in, so a store has it.
                    let keep_working = name != provider && name != SECOND_COPILOT;
                    if sign_ins
                        .credentials
                        .take_repair(&name, as_of, found, keep_working)
                    {
                        sign_ins.rebuild(&name);
                        taken = true;
                    }
                }
                Err(error) => sign_ins.tell_unread(&name, &error),
            }
        }
        Ok(taken)
    }

    /// Whether the turn leaves here, between two of its steps, for the next daemon to go on with.
    /// Only a turn with a journal entry can: a sub-agent's steps are saved nowhere.
    fn leaves(&self, sign_ins: &SignIns) -> bool {
        self.waiter.is_some() && sign_ins.leaving.is_cancelled()
    }

    fn check_stop(&self, sign_ins: &SignIns, cancel: &CancelToken) -> Result<(), ModelError> {
        if sign_ins.stopping.is_cancelled() {
            return Err(self.leave("the daemon is stopping"));
        }
        // One that somebody stopped is over, and must not come back in the next daemon.
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        if self.leaves(sign_ins) {
            return Err(self.leave("the daemon is about to restart"));
        }
        Ok(())
    }

    fn pause(
        &self,
        time: Duration,
        sign_ins: &SignIns,
        cancel: &CancelToken,
    ) -> Result<(), ModelError> {
        cancel.beat();
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.check_stop(sign_ins, cancel)?;
            std::thread::sleep(STOP_CHECK);
        }
        Ok(())
    }

    fn leave(&self, why: &str) -> ModelError {
        self.left.store(true, Ordering::SeqCst);
        ModelError::SignInRefused {
            provider: None,
            why: why.into(),
        }
    }

    /// A lost sign-in can cut this machine off from the others' notes too, and then another copy
    /// takes its scheduled run over. Reads them afresh before the run goes on, and leaves it to one
    /// that did.
    fn still_ours(&self, sign_ins: &SignIns, cancel: &CancelToken) -> Result<(), ModelError> {
        let Some((waiter, copies)) = self
            .waiter
            .as_ref()
            .and_then(|w| Some((w, w.copies.as_ref()?)))
        else {
            return Ok(());
        };
        let back_ms = sign_ins.clock.now_ms();
        loop {
            match copies.taken_over(&waiter.key, waiter.began_ms, back_ms) {
                Some(false) => return Ok(()),
                Some(true) => return Err(self.leave("another copy of the agent has this run")),
                None => self.pause(Duration::from_secs(1), sign_ins, cancel)?,
            }
        }
    }
}

impl<'a, M> ModelExecutor for WaitsForSignIn<M>
where
    M: Deref<Target = dyn ModelExecutor + 'a> + Send + Sync,
{
    fn not_yet(&self) -> Option<NotYet> {
        self.model.not_yet()
    }

    fn worth_asking(&self) -> bool {
        self.model.worth_asking()
    }

    fn stopped(&self) -> bool {
        self.model.stopped()
    }

    fn hand_over(&self, other: Arc<dyn ModelExecutor>) -> Arc<dyn ModelExecutor> {
        self.model.hand_over(other)
    }

    fn identity(&self) -> *const () {
        self.model.identity()
    }

    fn cached_token_expiry_ms(&self) -> Option<u64> {
        self.model.cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let Some(sign_ins) = &self.sign_ins else {
            return self.model.complete(request, cancel);
        };
        // One that is to wait would only ask again and again, and keep the daemon from ending. A
        // job that went on after a yes too: the next daemon tells it what came of that.
        let held = cancel.is_paused() && cancel.must_stop();
        if (held || self.leaves(sign_ins)) && !cancel.is_cancelled() {
            return Err(self.leave("the daemon is about to restart"));
        }
        let ask = |moved: &Moved| {
            let Some((model, name)) = moved else {
                return self.model.complete(request, cancel);
            };
            if let Some(NotYet { provider, why }) = model.not_yet() {
                let provider = Some(provider);
                return Err(ModelError::SignInRefused { provider, why });
            }
            let mut request = request.clone();
            if request.model == self.named {
                request.may_ask(name)?;
                request.model.clone_from(name);
            }
            let stream = model.complete(&request, cancel)?;
            Ok(Box::new(stream.map(|event| {
                event.map(|event| match event {
                    ModelEvent::Usage(usage) => ModelEvent::Usage(Usage {
                        by_another: true,
                        ..usage
                    }),
                    other => other,
                })
            })) as ModelStream)
        };
        let tell = |event, level, why: &str| {
            let now = sign_ins.clock.now_ms();
            let event = TelemetryEvent::new("daemon", event, level, now)
                .attr("lane", self.lane.as_str())
                .attr("why", why);
            sign_ins.sink.emit(event);
        };
        let _looks = Looks {
            sign_ins,
            lane: self.lane,
            cancel,
        };
        // Dropping the last look's wait only after the next one is noted keeps when it began.
        let mut waiting = None;
        loop {
            let asked = self.moved();
            let (provider, why) = match self.noted(sign_ins, &asked, ask(&asked)) {
                Err(ModelError::SignInRefused { provider, why }) => (provider, why),
                answered if waiting.is_none() => return answered,
                answered => {
                    tell("sign_in_wait_over", Level::Info, "");
                    self.still_ours(sign_ins, cancel)?;
                    return answered;
                }
            };
            let provider = provider.unwrap_or_else(|| {
                sign_ins
                    .live()
                    .agent
                    .lane(self.lane)
                    .provider
                    .clone()
                    .unwrap_or_default()
            });
            if waiting.is_none() {
                tell("sign_in_refused", Level::Warn, &why);
                // Restarts while it waits are not attempts that failed.
                if let Some(waiter) = &self.waiter
                    && let Err(e) = waiter.arc.note_turn_waits(&waiter.key)
                {
                    tell("sign_in_wait_unnoted", Level::Warn, &e.to_string());
                }
            }
            let now = sign_ins.clock.now_ms();
            let unread = NotYet {
                provider: provider.clone(),
                why,
            };
            let noted = sign_ins.credentials.wait_for_sign_in(unread, now);
            waiting = Some((noted, cancel.waiting()));
            self.wait(sign_ins, &asked, cancel, &provider, now)?;
            // Whoever gave up on the answer and asked again gets the same one.
            if let Some(waiter) = &self.waiter
                && let Err(e) = waiter.arc.join_resent(&waiter.key, now)
            {
                tell("resent_messages_unread", Level::Warn, &e.to_string());
            }
        }
    }
}
