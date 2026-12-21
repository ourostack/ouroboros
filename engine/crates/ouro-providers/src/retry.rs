//! Bounded, honest retries against one provider. A retry waits as long as the provider asked
//! (`Retry-After`), or a capped, jittered exponential backoff when it did not say, and only for
//! errors a wait can fix: a rate limit (429) or an unavailable or overloaded service (5xx, 529,
//! a dropped stream). A refused credential, a request too large for the context window or a
//! spent quota is returned at once. A provider that asks for a longer wait than the policy
//! allows gets its error returned at once too, so a [`crate::FailoverChain`] or an account pool
//! moves on instead of the turn stalling. Time, sleep and randomness are injected: tests never
//! sleep.

use crate::wire::{prime_stream, retry_after_hint_ms};
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Rng,
};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        let mut left = ms;
        while left > 0 && !cancel.is_cancelled() {
            let slice = left.min(SLEEP_SLICE_MS);
            std::thread::sleep(Duration::from_millis(slice));
            left -= slice;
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

/// When and how long to retry. The defaults match the official Anthropic and OpenAI SDKs: two
/// retries, backoff from 0.5 s doubling to at most 8 s less up to 25% jitter, and a
/// `Retry-After` honored up to 60 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt; 0 never retries.
    pub max_retries: u32,
    /// The first backoff; each later one doubles.
    pub base_delay_ms: u64,
    /// The longest backoff.
    pub max_delay_ms: u64,
    /// The longest `Retry-After` worth waiting for. A longer one gives up at once.
    pub max_retry_after_ms: u64,
    /// The most time one request may spend, attempts and waits together, before giving up.
    pub max_elapsed_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_delay_ms: 500,
            max_delay_ms: 8_000,
            max_retry_after_ms: 60_000,
            max_elapsed_ms: 60_000,
        }
    }
}

/// What to do after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// Wait this long, then try again.
    Retry { wait_ms: u64 },
    /// Return the error.
    GiveUp(GiveUpReason),
}

/// Why an error is returned instead of retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiveUpReason {
    /// No wait fixes it: a refused credential, an invalid or too-large request, a spent quota,
    /// a cancel.
    NotRetryable,
    /// The policy's retries are spent.
    RetriesExhausted,
    /// The provider asked for a longer wait than the policy allows.
    RetryAfterTooLong,
    /// The wait would take the request past the policy's time budget.
    BudgetExhausted,
}

impl GiveUpReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRetryable => "not_retryable",
            Self::RetriesExhausted => "retries_exhausted",
            Self::RetryAfterTooLong => "retry_after_too_long",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

/// True for the errors a wait can fix: a rate limit or an unavailable service.
pub fn is_retryable(error: &ModelError) -> bool {
    matches!(
        error,
        ModelError::RateLimited { .. } | ModelError::Unavailable(_)
    )
}

impl RetryPolicy {
    /// Never retries.
    pub fn none() -> Self {
        Self {
            max_retries: 0,
            ..Self::default()
        }
    }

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

    /// The decision after `error`, given the retries already made and the time spent so far.
    /// A `Retry-After` the provider sent is waited out exactly; without one (or with 0) the
    /// backoff applies.
    pub fn decide(
        &self,
        error: &ModelError,
        retries_done: u32,
        elapsed_ms: u64,
        jitter: u64,
    ) -> RetryDecision {
        if !is_retryable(error) {
            return RetryDecision::GiveUp(GiveUpReason::NotRetryable);
        }
        if retries_done >= self.max_retries {
            return RetryDecision::GiveUp(GiveUpReason::RetriesExhausted);
        }
        let wait_ms = match retry_after_hint_ms(error) {
            Some(ms) if ms > self.max_retry_after_ms => {
                return RetryDecision::GiveUp(GiveUpReason::RetryAfterTooLong);
            }
            Some(ms) if ms > 0 => ms,
            _ => self.backoff_ms(retries_done + 1, jitter),
        };
        if elapsed_ms.saturating_add(wait_ms) > self.max_elapsed_ms {
            return RetryDecision::GiveUp(GiveUpReason::BudgetExhausted);
        }
        RetryDecision::Retry { wait_ms }
    }
}

fn error_kind(error: &ModelError) -> &'static str {
    match error {
        ModelError::RateLimited { .. } => "rate_limited",
        ModelError::QuotaExhausted(_) => "quota_exhausted",
        ModelError::Unavailable(_) => "unavailable",
        ModelError::ContextOverflow(_) => "context_overflow",
        ModelError::InvalidRequest(_) => "invalid_request",
        ModelError::UnsupportedModel(_) => "unsupported_model",
        ModelError::Invalid(_) => "invalid",
        ModelError::Cancelled => "cancelled",
    }
}

/// Retries one provider's start failures under a [`RetryPolicy`]. The first event is pulled
/// before returning, so an outage reported inside the stream before any output (an
/// `overloaded_error` event, a connection dropped before the first token) is retried like an
/// HTTP error. Once output has flowed, an error is returned to the caller; failing over
/// mid-stream is [`crate::FailoverChain`]'s job, and each entry of a chain can be a
/// `RetryingExecutor`. Every retry and every give-up on a retryable error is reported to the
/// telemetry sink (`provider_retry`, `provider_retry_gave_up`).
pub struct RetryingExecutor {
    inner: Arc<dyn ModelExecutor>,
    policy: RetryPolicy,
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
            clock,
            rng,
            sleeper,
            sink,
        }
    }

    pub fn policy(&self) -> &RetryPolicy {
        &self.policy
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
        let started = self.clock.now_ms();
        let mut retries = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let error = match self.inner.complete(request, cancel).and_then(prime_stream) {
                Ok(stream) => return Ok(stream),
                Err(e) => e,
            };
            let now = self.clock.now_ms();
            let elapsed = now.saturating_sub(started);
            match self.policy.decide(&error, retries, elapsed, self.jitter()) {
                RetryDecision::Retry { wait_ms } => {
                    retries += 1;
                    self.sink.emit(
                        TelemetryEvent::new("providers", "provider_retry", Level::Warn, now)
                            .attr("model", request.model.as_str())
                            .attr("attempt", u64::from(retries))
                            .attr("wait_ms", wait_ms)
                            .attr("error", error_kind(&error)),
                    );
                    if !self.sleeper.sleep(wait_ms, cancel) {
                        return Err(ModelError::Cancelled);
                    }
                }
                RetryDecision::GiveUp(GiveUpReason::NotRetryable) => return Err(error),
                RetryDecision::GiveUp(reason) => {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "providers",
                            "provider_retry_gave_up",
                            Level::Warn,
                            now,
                        )
                        .attr("model", request.model.as_str())
                        .attr("retries", u64::from(retries))
                        .attr("reason", reason.as_str())
                        .attr("error", error_kind(&error)),
                    );
                    return Err(error);
                }
            }
        }
    }
}
