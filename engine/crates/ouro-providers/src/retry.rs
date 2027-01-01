//! Retries for a lane whose models are all rate limited (429) or unavailable (5xx, 529, a
//! dropped stream): wait as long as the provider asked (`Retry-After`) or a capped, jittered
//! exponential backoff, whichever is longer, until the waits add up to the budget. A refused
//! credential, a request too large for the context window or a spent quota is returned at
//! once. Time, sleep and randomness are injected: tests never sleep.

use crate::failover::continuation_request;
use crate::wire::{prime_stream, retry_after_hint_ms};
use ouro_core::exec::{
    Alive, CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, Rng,
};
use ouro_core::message::ContentBlock;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long [`ThreadSleeper`] sleeps between cancel checks.
const SLEEP_SLICE_MS: u64 = 50;

/// Waits between attempts.
pub trait Sleeper: Send + Sync {
    /// Waits `ms` milliseconds, or less if `cancel` fires first. False when cancelled.
    fn sleep(&self, ms: u64, cancel: &CancelToken) -> bool;
}

/// Sleeps the calling thread, in slices short enough that a cancel takes effect within 50 ms.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&self, ms: u64, cancel: &CancelToken) -> bool {
        // Counted on the clock: a busy machine can return from each slice several times late.
        let (started, wait) = (Instant::now(), Duration::from_millis(ms));
        while !cancel.is_cancelled() {
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(SLEEP_SLICE_MS)));
        }
        !cancel.is_cancelled()
    }
}

/// Records each wait instead of sleeping, for tests and simulation. Built with
/// [`RecordingSleeper::advancing`], it also moves a [`ManualClock`] forward by each wait, so
/// time budgets behave as if the time had passed.
#[derive(Default)]
pub struct RecordingSleeper {
    waits: Mutex<Vec<u64>>,
    clock: Option<Arc<ManualClock>>,
}

impl RecordingSleeper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn advancing(clock: Arc<ManualClock>) -> Self {
        Self {
            waits: Mutex::new(Vec::new()),
            clock: Some(clock),
        }
    }

    /// Every wait so far, in order.
    pub fn waits(&self) -> Vec<u64> {
        lock(&self.waits).clone()
    }

    pub fn total_ms(&self) -> u64 {
        lock(&self.waits)
            .iter()
            .fold(0, |a, w| a.saturating_add(*w))
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, ms: u64, cancel: &CancelToken) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        lock(&self.waits).push(ms);
        if let Some(clock) = &self.clock {
            clock.advance(ms);
        }
        !cancel.is_cancelled()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long to keep retrying, and how far apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The first backoff; each later one doubles.
    pub base_delay_ms: u64,
    /// The longest backoff.
    pub max_delay_ms: u64,
    /// The most time one request may spend waiting between attempts before giving up. The
    /// attempts' own time doesn't count: a provider slow to refuse has given no time to recover.
    pub max_wait_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base_delay_ms: 500,
            // 8 s: Claude 12-14, the Anthropic and OpenAI SDKs' longest backoff; documented
            max_delay_ms: 8_000,
            // 2 min: Claude 12-22, outlasts a per-minute rate limit's full reset; guess, not measured
            max_wait_ms: 120_000,
        }
    }
}

/// True for the errors a wait can fix: a rate limit or an unavailable service.
pub fn is_retryable(error: &ModelError) -> bool {
    matches!(
        error,
        ModelError::RateLimited { .. } | ModelError::Unavailable(_) | ModelError::Unreachable(_)
    )
}

impl RetryPolicy {
    /// The backoff before retry number `retry` (counting from 1): `base_delay_ms` doubled per
    /// earlier retry, capped at `max_delay_ms`, less up to a quarter of it chosen by `jitter`
    /// (any random number).
    pub fn backoff_ms(&self, retry: u32, jitter: u64) -> u64 {
        let doublings = retry.saturating_sub(1).min(32);
        let full = self
            .base_delay_ms
            .saturating_mul(1u64 << doublings)
            .min(self.max_delay_ms);
        let spread = full / 4;
        full - jitter % (spread + 1)
    }

    /// How long to wait before trying again after `error`: as long as the provider asked, or
    /// the backoff when that is longer, so a provider that keeps asking for one second is not
    /// asked every second. `None` gives up: no wait fixes the error, or the wait would pass
    /// `max_wait_ms`, of which `waited_ms` is spent.
    pub fn wait_ms(
        &self,
        error: &ModelError,
        retries_done: u32,
        waited_ms: u64,
        jitter: u64,
    ) -> Option<u64> {
        let backoff = self.backoff_ms(retries_done.saturating_add(1), jitter);
        let wait = retry_after_hint_ms(error).unwrap_or(0).max(backoff);
        // A zero backoff would never spend the budget on a persistently broken stream.
        (is_retryable(error) && wait > 0 && wait <= self.max_wait_ms.saturating_sub(waited_ms))
            .then_some(wait)
    }
}

fn error_kind(error: &ModelError) -> &'static str {
    match error {
        ModelError::RateLimited { .. } => "rate_limited",
        ModelError::QuotaExhausted(_) => "quota_exhausted",
        ModelError::Unavailable(_) | ModelError::Unreachable(_) => "unavailable",
        ModelError::ContextOverflow(_) => "context_overflow",
        ModelError::InvalidRequest(_) => "invalid_request",
        ModelError::Refused(_) | ModelError::RefusedForNow { .. } => "refused",
        ModelError::UnsupportedModel(_) => "unsupported_model",
        ModelError::SignInRefused { .. } => "sign_in_refused",
        ModelError::SignInMissing { .. } => "sign_in_missing",
        ModelError::Invalid(_) => "invalid",
        ModelError::Cancelled => "cancelled",
    }
}

/// `error`, saying how many tries were spent on it when there was more than one.
fn gave_up(error: ModelError, retries: u32, elapsed_ms: u64) -> ModelError {
    if retries == 0 {
        return error;
    }
    let what = match error {
        ModelError::Unavailable(what) | ModelError::Unreachable(what) => what,
        other => other.to_string(),
    };
    ModelError::Unavailable(format!(
        "{what}; gave up after {} tries over {} s",
        retries + 1,
        elapsed_ms / 1000
    ))
}

/// Retries a lane under one [`RetryPolicy`] budget, including interruptions after text has
/// streamed but before a tool call is released. It goes around a [`crate::FailoverChain`],
/// not inside one: a fallback that can answer does so before the lane waits.
/// Every retry and every give-up on a retryable error is reported to the telemetry sink
/// (`provider_retry`, `provider_retry_gave_up`).
#[derive(Clone)]
pub struct RetryingExecutor {
    inner: Arc<dyn ModelExecutor>,
    policy: RetryPolicy,
    retry_connections: bool,
    clock: Arc<dyn Clock>,
    rng: Arc<dyn Rng>,
    sleeper: Arc<dyn Sleeper>,
    sink: Arc<dyn TelemetrySink>,
}

impl RetryingExecutor {
    pub fn new(
        inner: Arc<dyn ModelExecutor>,
        policy: RetryPolicy,
        clock: Arc<dyn Clock>,
        rng: Arc<dyn Rng>,
        sleeper: Arc<dyn Sleeper>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            inner,
            policy,
            retry_connections: true,
            clock,
            rng,
            sleeper,
            sink,
        }
    }

    pub fn policy(&self) -> &RetryPolicy {
        &self.policy
    }

    /// A probe still waits out a busy provider, but reports a failed connection at once.
    pub fn for_probe(mut self) -> Self {
        self.retry_connections = false;
        self
    }

    fn jitter(&self) -> u64 {
        let mut bytes = [0u8; 8];
        self.rng.fill(&mut bytes);
        u64::from_le_bytes(bytes)
    }
}

impl ModelExecutor for RetryingExecutor {
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        self.inner.cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        cancel.skip_model_call();
        if request.silent_chat.is_some() {
            return crate::silent_chat::start(self, request, cancel).and_then(prime_stream);
        }
        self.stream(request, cancel, Arc::default())
    }
}

/// How long a request has gone unanswered, for who decides to ask beside it.
#[derive(Default)]
pub(crate) struct Tries {
    asked_ms: AtomicU64,
    /// How often the turn had heard from a provider when it was asked.
    heard: AtomicU64,
    out: AtomicBool,
    /// Whether nothing came back from the last try, so its silence goes on into the next.
    unheard: AtomicBool,
    /// Whether a provider refused the last try and the next hasn't begun.
    put_off: AtomicBool,
}

impl Tries {
    fn asked(&self, now_ms: u64, heard: u64) {
        if !self.unheard.load(Ordering::SeqCst) {
            self.asked_ms.store(now_ms, Ordering::SeqCst);
        }
        self.heard.store(heard, Ordering::SeqCst);
        self.out.store(true, Ordering::SeqCst);
        self.unheard.store(false, Ordering::SeqCst);
        self.put_off.store(false, Ordering::SeqCst);
    }

    /// `heard` is how often the turn has heard from a provider by now. A connection that opened
    /// and then dropped without a word was as silent as one that never opened.
    fn failed(&self, error: &ModelError, heard: u64) {
        let lost = matches!(
            error,
            ModelError::Unreachable(_) | ModelError::Unavailable(_)
        );
        let unheard = lost && heard == self.heard.load(Ordering::SeqCst);
        self.unheard.store(unheard, Ordering::SeqCst);
        self.put_off.store(!unheard, Ordering::SeqCst);
        self.out.store(false, Ordering::SeqCst);
    }

    /// Since when no provider has answered it, waits between lost connections included. `None`
    /// before its first try, and while it waits to try again after a refusal.
    pub(crate) fn unanswered_since(&self) -> Option<u64> {
        (self.out.load(Ordering::SeqCst) || self.unheard.load(Ordering::SeqCst))
            .then(|| self.asked_ms.load(Ordering::SeqCst))
    }

    /// Whether it only waits to try again after a refusal.
    pub(crate) fn is_put_off(&self) -> bool {
        self.put_off.load(Ordering::SeqCst)
    }
}

impl RetryingExecutor {
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) fn emit(&self, event: TelemetryEvent) {
        self.sink.emit(event);
    }

    /// `request` asked by itself, told in `tries`.
    pub(crate) fn stream(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
        tries: Arc<Tries>,
    ) -> Result<ModelStream, ModelError> {
        let mut stream = RetryingStream {
            executor: self.clone(),
            tries,
            request: request.clone(),
            cancel: cancel.clone(),
            started: self.clock.now_ms(),
            retries: 0,
            waited: 0,
            current: None,
            emitted_text: String::new(),
            released_tool: false,
        };
        stream.open()?;
        Ok(Box::new(stream))
    }
}

struct RetryingStream {
    executor: RetryingExecutor,
    tries: Arc<Tries>,
    request: ModelRequest,
    cancel: CancelToken,
    started: u64,
    retries: u32,
    waited: u64,
    current: Option<ModelStream>,
    emitted_text: String,
    released_tool: bool,
}

impl RetryingStream {
    fn open(&mut self) -> Result<(), ModelError> {
        let continuation = (!self.emitted_text.is_empty())
            .then(|| continuation_request(&self.request, &self.emitted_text));
        loop {
            if self.cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let request = continuation.as_ref().unwrap_or(&self.request);
            self.cancel.asks_model(request.asked_model());
            let now = self.executor.clock.now_ms();
            self.tries.asked(now, self.cancel.times_heard());
            match self
                .cancel
                .call_model(self.executor.inner.as_ref(), request, None)
                .and_then(prime_stream)
            {
                Ok(stream) => {
                    self.current = Some(stream);
                    return Ok(());
                }
                Err(error) => self.wait(error)?,
            }
        }
    }

    fn wait(&mut self, error: ModelError) -> Result<(), ModelError> {
        let exec = &self.executor;
        self.tries.failed(&error, self.cancel.times_heard());
        // A blocked request goes to the next model as it was, never with words added to it.
        let begun = self.request.is_handed_over() && !self.emitted_text.is_empty();
        if !is_retryable(&error)
            || begun
            || (!exec.retry_connections && matches!(error, ModelError::Unreachable(_)))
        {
            return Err(error);
        }
        if self.cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let now = exec.clock.now_ms();
        let Some(wait_ms) = exec
            .policy
            .wait_ms(&error, self.retries, self.waited, exec.jitter())
        else {
            let elapsed = now.saturating_sub(self.started);
            exec.sink.emit(
                TelemetryEvent::new("providers", "provider_retry_gave_up", Level::Warn, now)
                    .attr("model", self.request.model.as_str())
                    .attr("retries", u64::from(self.retries))
                    .attr("elapsed_ms", elapsed)
                    .attr("error", error_kind(&error)),
            );
            return Err(gave_up(error, self.retries, elapsed));
        };
        self.retries += 1;
        self.waited += wait_ms;
        exec.sink.emit(
            TelemetryEvent::new("providers", "provider_retry", Level::Warn, now)
                .attr("model", self.request.model.as_str())
                .attr("attempt", u64::from(self.retries))
                .attr("wait_ms", wait_ms)
                .attr("error", error_kind(&error)),
        );
        if !exec.sleeper.sleep(wait_ms, &self.cancel) {
            return Err(ModelError::Cancelled);
        }
        Ok(())
    }
}

impl Iterator for RetryingStream {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.current.as_mut()?.next()? {
                Ok(event) => {
                    match &event {
                        ModelEvent::TextDelta(text) => self.emitted_text.push_str(text),
                        ModelEvent::Block(ContentBlock::ToolUse { .. }) => {
                            self.released_tool = true
                        }
                        ModelEvent::Stop(_) => self.current = None,
                        _ => {}
                    }
                    return Some(Ok(event));
                }
                Err(error) => {
                    self.current = None;
                    if self.released_tool {
                        return Some(Err(error));
                    }
                    self.request.partway = true;
                    // The next try can be silent as long before its first words as the first one was.
                    let _open = self.cancel.alive_while(Alive::ModelOpen);
                    if let Err(error) = self.wait(error).and_then(|()| self.open()) {
                        return Some(Err(error));
                    }
                }
            }
        }
    }
}
