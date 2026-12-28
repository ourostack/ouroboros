//! Holds a turn whose provider refuses the agent's sign-in, until a model answers again.
//!
//! The wait is inside the turn, at the model call that was refused, so every kind of turn has it
//! and none of the turn's work is lost. Three things end it: the lane gets another credential or
//! another model, the model answers after all, or the turn or daemon is stopped.

use crate::credentials::{
    CredentialError, CredentialLookup, CredentialManager, SECOND_COPILOT, is_copilot,
};
use crate::heart::copies::Copies;
use crate::providers::{LOOK_AGAIN, LaneExecutorRegistry, LiveLanes, parse_lane_fallbacks};
use ouro_arc::ArcStore;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream, NotYet};
use ouro_mind::LaneName;
use ouro_mind::bundle::BundleWatcher;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often a waiting turn asks a model that refused it again, with nothing here changed. The
/// provider may have been wrong, and a fallback may be back.
// 60 s: lane lost-sign-in-never-stops-us, 2026-12-25, a guess: `ouro-v2 auth` ends the wait within
// seconds, so this only sets how late a turn hears of a change nobody told the daemon about.
pub(crate) const ASK_AGAIN: Duration = Duration::from_secs(60);

/// How soon a stop ends the wait.
const STOP_CHECK: Duration = Duration::from_millis(50);

/// Which lanes' providers refused the agent's sign-in when a turn last asked them.
#[derive(Default)]
pub(crate) struct Refusals(Mutex<HashMap<&'static str, Asked>>);

/// How a lane stood when a turn asked its model: an answer that comes after a later refusal, or
/// either one after a change of lanes, says nothing of the sign-in now.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Asked {
    /// How many times the lane's model or credential was replaced.
    lanes: u64,
    refusals: u64,
    refused: bool,
}

impl Refusals {
    fn all(&self) -> MutexGuard<'_, HashMap<&'static str, Asked>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn asking(&self, lane: LaneName) -> Asked {
        *self.all().entry(lane.as_str()).or_default()
    }

    fn refused(&self, lane: LaneName, asked: Asked) {
        let mut all = self.all();
        let now = all.entry(lane.as_str()).or_default();
        if now.lanes == asked.lanes {
            now.refusals += 1;
            now.refused = true;
        }
    }

    fn answered(&self, lane: LaneName, asked: Asked) {
        let mut all = self.all();
        let now = all.entry(lane.as_str()).or_default();
        if (now.lanes, now.refusals) == (asked.lanes, asked.refusals) {
            now.refused = false;
        }
    }

    /// `lane` got another executor: a refusal says nothing of another credential. Called with the
    /// live lanes locked, so nobody takes up the new executor and still counts it as the old one.
    pub(crate) fn replaced(&self, lane: LaneName) {
        let mut all = self.all();
        let now = all.entry(lane.as_str()).or_default();
        now.lanes += 1;
        now.refused = false;
    }

    /// Whether `lane`'s provider refused the sign-in the last time a turn asked it, with nothing
    /// changed since. No turn that asked is no refusal.
    pub(crate) fn stands(&self, lane: LaneName) -> bool {
        self.asking(lane).refused
    }
}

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
    pub(crate) refusals: Arc<Refusals>,
}

impl SignIns {
    fn live(&self) -> Arc<LiveLanes> {
        Arc::clone(&self.lanes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// How many times `lane`'s executor was replaced, for a turn about to ask `model`. A turn picks
    /// its model before it waits for its conversation, so the lane may have another by now: then
    /// `u64::MAX`, which no count matches, and what the old one says is no news of the new one.
    fn replacements(&self, lane: LaneName, model: *const ()) -> u64 {
        let live = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        match live.executor(lane) {
            Some(now) if Arc::as_ptr(&now).cast::<()>() != model => u64::MAX,
            _ => self.refusals.asking(lane).lanes,
        }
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
}

/// The journal entry of a turn that waits.
pub(crate) struct Waiter {
    pub(crate) arc: ArcStore,
    pub(crate) key: String,
    /// Set for a scheduled run, which another copy of the agent may take over meanwhile.
    pub(crate) copies: Option<Arc<Copies>>,
    pub(crate) began_ms: u64,
}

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
    moved: Mutex<Option<(Arc<dyn ModelExecutor>, String)>>,
    left: AtomicBool,
    /// How many times the lane's executor was replaced when this turn took up the one it asks, so
    /// what an old one says is never taken for the new one's word.
    lanes: AtomicU64,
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
        let asked = std::ptr::from_ref(&*model).cast::<()>();
        let lanes = (sign_ins.as_ref()).map_or(0, |s| s.replacements(lane, asked));
        Self {
            lanes: AtomicU64::new(lanes),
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

    fn moved(&self) -> Option<(Arc<dyn ModelExecutor>, String)> {
        let moved = self.moved.lock().unwrap_or_else(PoisonError::into_inner);
        moved.clone()
    }

    /// Takes up the lane's model if it isn't the one asked last.
    fn move_on(&self, sign_ins: &SignIns) -> bool {
        let (live, lanes) = {
            let live = sign_ins.lanes.lock();
            let live = live.unwrap_or_else(PoisonError::into_inner);
            (Arc::clone(&live), sign_ins.refusals.asking(self.lane).lanes)
        };
        let mut moved = self.moved.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = moved
            .as_ref()
            .map_or(std::ptr::from_ref(&*self.model).cast::<()>(), |(m, _)| {
                Arc::as_ptr(m).cast()
            });
        match (live.executor(self.lane), &live.agent.lane(self.lane).model) {
            (Some(now), Some(name)) if Arc::as_ptr(&now).cast::<()>() != asked => {
                *moved = Some((now, name.clone()));
                self.lanes.store(lanes, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Waits until the model is worth asking again. The turn beats all the while, so nothing takes
    /// it for one that hangs.
    fn wait(
        &self,
        sign_ins: &SignIns,
        cancel: &CancelToken,
        provider: &str,
        refused_ms: u64,
    ) -> Result<(), ModelError> {
        let since = Instant::now();
        while !self.move_on(sign_ins) {
            // A Mac that slept has waited too, and `since` stands still meanwhile.
            let elapsed = sign_ins.clock.now_ms().saturating_sub(refused_ms);
            if since.elapsed() >= ASK_AGAIN || Duration::from_millis(elapsed) >= ASK_AGAIN {
                self.refresh(sign_ins, cancel, provider)?;
                self.move_on(sign_ins);
                break;
            }
            self.pause(LOOK_AGAIN, sign_ins, cancel)?;
        }
        self.check_stop(sign_ins, cancel)
    }

    fn refresh(
        &self,
        sign_ins: &SignIns,
        cancel: &CancelToken,
        provider: &str,
    ) -> Result<(), ModelError> {
        let names = sign_ins.refused_on(self.lane, provider);
        if names.is_empty() {
            return Ok(());
        }
        self.check_stop(sign_ins, cancel)?;
        // The vault may take seconds. A cancelled turn or an explicit reload need not wait
        // for it. Only this turn, never the reader, can install the result.
        let credentials = Arc::clone(&sign_ins.credentials);
        let stopped = sign_ins.stopping.clone();
        let cancelled = cancel.clone();
        let read = std::thread::spawn(move || {
            names
                .into_iter()
                .take_while(|_| !stopped.is_cancelled() && !cancelled.is_cancelled())
                .map(|name| {
                    let as_of = credentials.times_forgotten(&name);
                    // Bound a keychain helper to one existing poll interval.
                    let found = credentials.read_for_retry(&name, LOOK_AGAIN);
                    (name, as_of, found)
                })
                .collect::<Vec<_>>()
        });
        while !read.is_finished() {
            self.pause(STOP_CHECK, sign_ins, cancel)?;
            if self.move_on(sign_ins) {
                return Ok(());
            }
        }
        let readings = read
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let _watcher = sign_ins
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_stop(sign_ins, cancel)?;
        if self.move_on(sign_ins) {
            return Ok(());
        }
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
                    }
                }
                Err(CredentialError::Missing { .. }) => {}
                Err(error) => sign_ins.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "sign_in_unread",
                        Level::Warn,
                        sign_ins.clock.now_ms(),
                    )
                    .attr("credential", name)
                    .attr("why", sign_ins.credentials.redact(&error.to_string())),
                ),
            }
        }
        Ok(())
    }

    fn check_stop(&self, sign_ins: &SignIns, cancel: &CancelToken) -> Result<(), ModelError> {
        if sign_ins.stopping.is_cancelled() {
            return Err(self.leave("the daemon is stopping"));
        }
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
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

    fn stopped(&self) -> bool {
        self.model.stopped()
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
        // Whether the last ask got as far as the provider.
        let reached = Cell::new(true);
        let ask = || {
            reached.set(true);
            let Some((model, name)) = self.moved() else {
                return self.model.complete(request, cancel);
            };
            if let Some(NotYet { provider, why }) = model.not_yet() {
                reached.set(false);
                let provider = Some(provider);
                return Err(ModelError::SignInRefused { provider, why });
            }
            let mut request = request.clone();
            if request.model == self.named {
                request.model = name;
            }
            model.complete(&request, cancel)
        };
        let tell = |event, level, why: &str| {
            let now = sign_ins.clock.now_ms();
            let event = TelemetryEvent::new("daemon", event, level, now)
                .attr("lane", self.lane.as_str())
                .attr("why", why);
            sign_ins.sink.emit(event);
        };
        // Dropping the last look's wait only after the next one is noted keeps when it began.
        let mut waiting = None;
        loop {
            let asked = Asked {
                lanes: self.lanes.load(Ordering::SeqCst),
                ..sign_ins.refusals.asking(self.lane)
            };
            let answer = ask();
            match &answer {
                Ok(_) => sign_ins.refusals.answered(self.lane, asked),
                Err(ModelError::SignInRefused { .. }) if reached.get() => {
                    sign_ins.refusals.refused(self.lane, asked);
                }
                // Any other failure says nothing of the sign-in.
                Err(_) => {}
            }
            let (provider, why) = match answer {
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
                    && let Err(e) = waiter.arc.note_turn_step(&waiter.key)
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
            self.wait(sign_ins, cancel, &provider, now)?;
            // Whoever gave up on the answer and asked again gets the same one.
            if let Some(waiter) = &self.waiter
                && let Err(e) = waiter.arc.join_resent(&waiter.key, now)
            {
                tell("resent_messages_unread", Level::Warn, &e.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_stands_until_the_model_answers_a_later_ask_or_the_lanes_change() {
        let (outward, inner) = (LaneName::Outward, LaneName::Inner);
        let refusals = Refusals::default();
        assert!(!refusals.stands(outward));
        let slow = refusals.asking(outward);
        refusals.refused(outward, refusals.asking(outward));
        assert!(refusals.stands(outward) && !refusals.stands(inner));
        // Asked before the refusal, so its answer is older news.
        refusals.answered(outward, slow);
        assert!(refusals.stands(outward));
        refusals.answered(outward, refusals.asking(outward));
        assert!(!refusals.stands(outward));

        refusals.refused(outward, refusals.asking(outward));
        let old = refusals.asking(outward);
        refusals.replaced(inner);
        assert!(refusals.stands(outward), "another lane's change is no news");
        refusals.replaced(outward);
        assert!(!refusals.stands(outward));
        // The old credential's refusal says nothing of the new one.
        refusals.refused(outward, old);
        assert!(!refusals.stands(outward));
        // Nor does its answer.
        refusals.refused(outward, refusals.asking(outward));
        refusals.answered(outward, old);
        assert!(refusals.stands(outward));
    }

    /// Answers, or refuses and has its turn stopped, so that the turn doesn't wait.
    struct Old {
        refuses: bool,
    }

    impl ModelExecutor for Old {
        fn complete(
            &self,
            _: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if self.refuses {
                cancel.cancel();
                return Err(ModelError::SignInRefused {
                    provider: None,
                    why: "HTTP 401".into(),
                });
            }
            Ok(Box::new(std::iter::empty()))
        }
    }

    #[test]
    fn a_turn_that_picked_its_model_before_the_sign_in_was_renewed_says_nothing_of_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("synthetic.ouro");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            r#"{"name":"synthetic","humanFacing":{"provider":"synthetic","model":"synthetic-1"},"agentFacing":{"provider":"synthetic","model":"synthetic-1"}}"#,
        )
        .unwrap();
        let daemon = crate::Daemon::open(&root).unwrap();
        let lane = LaneName::Outward;
        daemon.deferred_lane_executor(lane, &CredentialLookup::default());
        let ask = |model: &dyn ModelExecutor| {
            let sign_ins = Some(daemon.lane_sign_ins());
            let waits = WaitsForSignIn::new(model, "synthetic-1", lane, sign_ins, None);
            let message = ouro_core::Message::user_text("hi");
            let request = ModelRequest::new("outward", "synthetic-1", vec![message]);
            waits.complete(&request, &CancelToken::new()).map(drop)
        };

        // Before any renewal, the model the turn was handed is the lane's own.
        assert!(ask(&Old { refuses: true }).is_err());
        assert!(daemon.sign_in_refused(lane));

        daemon.reload_credential("synthetic");
        assert!(ask(&Old { refuses: true }).is_err());
        assert!(!daemon.sign_in_refused(lane));

        daemon.refusals.refused(lane, daemon.refusals.asking(lane));
        ask(&Old { refuses: false }).unwrap();
        assert!(daemon.sign_in_refused(lane));
        let (_, renewed) = daemon.pin_lane(lane).unwrap();
        ask(&*renewed.unwrap()).unwrap();
        assert!(!daemon.sign_in_refused(lane));
    }
}
