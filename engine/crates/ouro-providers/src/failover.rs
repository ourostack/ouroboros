//! Multi-account pools (quota cooldowns within one provider) and opt-in, lane-guarded failover
//! across providers. Neither ever runs unless explicitly constructed from configuration.

use crate::wire::{prime_stream, quota_retry_after_ms};
use ouro_core::exec::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::sync::{Arc, Mutex};

pub const DEFAULT_COOLDOWN_MS: u64 = 5 * 60 * 1000;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct PoolState {
    until_ms: Vec<u64>,
    cursor: usize,
}

/// Round-robin over accounts, skipping any in cooldown. Time comes from the injected clock.
pub struct AccountPool {
    labels: Vec<String>,
    state: Mutex<PoolState>,
    clock: Arc<dyn Clock>,
    default_cooldown_ms: u64,
}

impl AccountPool {
    pub fn new(labels: Vec<String>, clock: Arc<dyn Clock>, default_cooldown_ms: u64) -> Self {
        let n = labels.len();
        Self {
            labels,
            state: Mutex::new(PoolState {
                until_ms: vec![0; n],
                cursor: 0,
            }),
            clock,
            default_cooldown_ms,
        }
    }

    pub fn len(&self) -> usize {
        self.labels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    pub fn label(&self, index: usize) -> Option<&str> {
        self.labels.get(index).map(String::as_str)
    }

    /// Next account not in cooldown, advancing the round-robin cursor past it.
    pub fn next_available(&self) -> Option<usize> {
        let now = self.clock.now_ms();
        let mut s = lock(&self.state);
        let n = self.labels.len();
        for offset in 0..n {
            let i = (s.cursor + offset) % n;
            if s.until_ms[i] <= now {
                s.cursor = (i + 1) % n;
                return Some(i);
            }
        }
        None
    }

    /// Cools an account down for `retry_after_ms` (or the pool default); returns the end time.
    pub fn cool_down(&self, index: usize, retry_after_ms: Option<u64>) -> Option<u64> {
        let until = self.clock.now_ms() + retry_after_ms.unwrap_or(self.default_cooldown_ms);
        let mut s = lock(&self.state);
        let slot = s.until_ms.get_mut(index)?;
        *slot = (*slot).max(until);
        Some(*slot)
    }

    pub fn cooldown_remaining_ms(&self, index: usize) -> u64 {
        let now = self.clock.now_ms();
        lock(&self.state)
            .until_ms
            .get(index)
            .map_or(0, |u| u.saturating_sub(now))
    }

    /// Milliseconds until some account is available again (0 when one is available now).
    pub fn earliest_available_in_ms(&self) -> u64 {
        (0..self.labels.len())
            .map(|i| self.cooldown_remaining_ms(i))
            .min()
            .unwrap_or(0)
    }
}

/// Several accounts of one provider behind one executor. A quota or rate-limit failure cools
/// that account down and tries the next; other errors are returned untouched.
pub struct PooledExecutor {
    pool: AccountPool,
    accounts: Vec<Arc<dyn ModelExecutor>>,
    sink: Arc<dyn TelemetrySink>,
    clock: Arc<dyn Clock>,
}

impl PooledExecutor {
    pub fn new(
        accounts: Vec<(String, Arc<dyn ModelExecutor>)>,
        clock: Arc<dyn Clock>,
        default_cooldown_ms: u64,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        let (labels, executors): (Vec<_>, Vec<_>) = accounts.into_iter().unzip();
        Self {
            pool: AccountPool::new(labels, clock.clone(), default_cooldown_ms),
            accounts: executors,
            sink,
            clock,
        }
    }

    pub fn pool(&self) -> &AccountPool {
        &self.pool
    }
}

impl ModelExecutor for PooledExecutor {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        for _ in 0..self.accounts.len() {
            let Some(index) = self.pool.next_available() else {
                break;
            };
            let outcome = self.accounts[index]
                .complete(request, cancel)
                .and_then(prime_stream);
            let (reason, retry) = match outcome {
                Ok(stream) => return Ok(stream),
                Err(e @ ModelError::QuotaExhausted(_)) => {
                    ("quota_exhausted", quota_retry_after_ms(&e))
                }
                Err(ModelError::RateLimited { retry_after_ms }) => ("rate_limited", retry_after_ms),
                Err(other) => return Err(other),
            };
            let until = self.pool.cool_down(index, retry);
            self.sink.emit(
                TelemetryEvent::new(
                    "providers",
                    "account_cooldown",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("account", self.pool.label(index).unwrap_or_default())
                .attr("reason", reason)
                .attr("until_ms", until.unwrap_or(0)),
            );
        }
        Err(ModelError::QuotaExhausted(format!(
            "all {} accounts are cooling down [retry_after_ms={}]",
            self.pool.len(),
            self.pool.earliest_available_in_ms()
        )))
    }
}

#[derive(Clone)]
pub struct FailoverEntry {
    pub lane: String,
    pub provider: String,
    pub model: String,
    pub executor: Arc<dyn ModelExecutor>,
}

impl FailoverEntry {
    pub fn new(lane: &str, provider: &str, model: &str, executor: Arc<dyn ModelExecutor>) -> Self {
        Self {
            lane: lane.into(),
            provider: provider.into(),
            model: model.into(),
            executor,
        }
    }
}

/// One recorded switch, kept so callers can tell the owner it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverTransition {
    pub lane: String,
    pub from_provider: String,
    pub from_model: String,
    /// `None` when the chain ran out of fallbacks.
    pub to_provider: Option<String>,
    pub to_model: Option<String>,
    pub reason: String,
    pub at_ms: u64,
}

impl FailoverTransition {
    pub fn describe(&self) -> String {
        match (&self.to_provider, &self.to_model) {
            (Some(p), Some(m)) => format!(
                "{} lane: {}/{} failed ({}); switched to {p}/{m}",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
            _ => format!(
                "{} lane: {}/{} failed ({}); no fallback left",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
        }
    }
}

/// Ordered providers for ONE lane. Built only from explicit `providerFallback` configuration;
/// it fails over on outage-class errors only and never crosses lanes.
pub struct FailoverChain {
    lane: String,
    entries: Vec<FailoverEntry>,
    sink: Arc<dyn TelemetrySink>,
    clock: Arc<dyn Clock>,
    log: Mutex<Vec<FailoverTransition>>,
}

impl FailoverChain {
    pub fn new(
        lane: &str,
        entries: Vec<FailoverEntry>,
        sink: Arc<dyn TelemetrySink>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelError> {
        if entries.is_empty() {
            return Err(ModelError::Invalid("failover chain has no entries".into()));
        }
        if let Some(bad) = entries.iter().find(|e| e.lane != lane) {
            return Err(ModelError::Invalid(format!(
                "failover entry {}/{} belongs to lane `{}`, not `{lane}`; lanes never fall back to each other",
                bad.provider, bad.model, bad.lane
            )));
        }
        Ok(Self {
            lane: lane.into(),
            entries,
            sink,
            clock,
            log: Mutex::new(Vec::new()),
        })
    }

    pub fn lane(&self) -> &str {
        &self.lane
    }

    pub fn transitions(&self) -> Vec<FailoverTransition> {
        lock(&self.log).clone()
    }

    /// Returns and clears the log (for reporting to the owner exactly once).
    pub fn take_transitions(&self) -> Vec<FailoverTransition> {
        std::mem::take(&mut *lock(&self.log))
    }

    fn record(&self, from: &FailoverEntry, to: Option<&FailoverEntry>, error: &ModelError) {
        let t = FailoverTransition {
            lane: self.lane.clone(),
            from_provider: from.provider.clone(),
            from_model: from.model.clone(),
            to_provider: to.map(|e| e.provider.clone()),
            to_model: to.map(|e| e.model.clone()),
            reason: error.to_string(),
            at_ms: self.clock.now_ms(),
        };
        let (name, level) = if to.is_some() {
            ("provider_failover", Level::Warn)
        } else {
            ("provider_failover_exhausted", Level::Error)
        };
        self.sink.emit(
            TelemetryEvent::new("providers", name, level, t.at_ms)
                .attr("lane", t.lane.as_str())
                .attr("from_provider", t.from_provider.as_str())
                .attr("from_model", t.from_model.as_str())
                .attr("to_provider", t.to_provider.clone().unwrap_or_default())
                .attr("to_model", t.to_model.clone().unwrap_or_default())
                .attr("reason", t.reason.as_str()),
        );
        lock(&self.log).push(t);
    }
}

impl ModelExecutor for FailoverChain {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request.lane != self.lane {
            return Err(ModelError::Invalid(format!(
                "request lane `{}` does not match failover chain lane `{}`",
                request.lane, self.lane
            )));
        }
        let mut last = ModelError::Invalid("failover chain has no entries".into());
        for (i, entry) in self.entries.iter().enumerate() {
            let mut req = request.clone();
            req.model = entry.model.clone();
            match entry.executor.complete(&req, cancel).and_then(prime_stream) {
                Ok(stream) => return Ok(stream),
                Err(e) if e.is_outage() => {
                    self.record(entry, self.entries.get(i + 1), &e);
                    last = e;
                }
                Err(other) => return Err(other),
            }
        }
        Err(last)
    }
}
