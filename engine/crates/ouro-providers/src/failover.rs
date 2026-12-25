//! Multi-account pools (quota cooldowns within one provider) and opt-in, lane-guarded failover
//! across providers. Neither ever runs unless explicitly constructed from configuration.

use crate::retry::is_retryable;
use crate::wire::{prime_stream, quota_retry_after_ms, retry_after_hint_ms};
use ouro_core::exec::{
    CancelToken, Clock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
};
use ouro_core::message::{ContentBlock, Message};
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
        // Saturating: a huge `Retry-After` parks the account "forever", never wraps to "now".
        let until = self
            .clock
            .now_ms()
            .saturating_add(retry_after_ms.unwrap_or(self.default_cooldown_ms));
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
    /// True when the switch happened after streaming had already begun.
    pub mid_stream: bool,
}

impl FailoverTransition {
    pub fn describe(&self) -> String {
        let phase = if self.mid_stream { " (mid-stream)" } else { "" };
        match (&self.to_provider, &self.to_model) {
            (Some(p), Some(m)) => format!(
                "{} lane: {}/{} failed{phase} ({}); switched to {p}/{m}",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
            _ => format!(
                "{} lane: {}/{} failed{phase} ({}); no fallback left",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
        }
    }
}

struct FailoverState {
    lane: String,
    entries: Vec<FailoverEntry>,
    sink: Arc<dyn TelemetrySink>,
    clock: Arc<dyn Clock>,
    log: Mutex<Vec<FailoverTransition>>,
}

impl FailoverState {
    /// `asked_ms` is when `from` was asked, unless it failed midway through its answer. A refusal
    /// slower than the transport's read timeout came in pieces, or after another request such as
    /// the one for the provider's model list.
    fn record(
        &self,
        from: &FailoverEntry,
        to: Option<&FailoverEntry>,
        error: &ModelError,
        mid_stream: bool,
        asked_ms: Option<u64>,
    ) {
        let t = FailoverTransition {
            lane: self.lane.clone(),
            from_provider: from.provider.clone(),
            from_model: from.model.clone(),
            to_provider: to.map(|e| e.provider.clone()),
            to_model: to.map(|e| e.model.clone()),
            reason: error.to_string(),
            at_ms: self.clock.now_ms(),
            mid_stream,
        };
        let (name, level) = if to.is_some() {
            ("provider_failover", Level::Warn)
        } else {
            ("provider_failover_exhausted", Level::Error)
        };
        let mut event = TelemetryEvent::new("providers", name, level, t.at_ms);
        if let Some(asked_ms) = asked_ms {
            event = event.attr("took_ms", t.at_ms.saturating_sub(asked_ms));
        }
        self.sink.emit(
            event
                .attr("lane", t.lane.as_str())
                .attr("from_provider", t.from_provider.as_str())
                .attr("from_model", t.from_model.as_str())
                .attr("to_provider", t.to_provider.clone().unwrap_or_default())
                .attr("to_model", t.to_model.clone().unwrap_or_default())
                .attr("mid_stream", t.mid_stream)
                .attr("reason", t.reason.as_str()),
        );
        lock(&self.log).push(t);
    }
}

/// Ordered providers for ONE lane. Built only from explicit `providerFallback` configuration;
/// it fails over on outage-class errors, a refused sign-in and a model the provider does not offer
/// (before and during streaming), and never crosses lanes.
pub struct FailoverChain {
    state: Arc<FailoverState>,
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
            state: Arc::new(FailoverState {
                lane: lane.into(),
                entries,
                sink,
                clock,
                log: Mutex::new(Vec::new()),
            }),
        })
    }

    pub fn lane(&self) -> &str {
        &self.state.lane
    }

    pub fn transitions(&self) -> Vec<FailoverTransition> {
        lock(&self.state.log).clone()
    }

    /// Returns and clears the log (for reporting to the owner exactly once).
    pub fn take_transitions(&self) -> Vec<FailoverTransition> {
        std::mem::take(&mut *lock(&self.state.log))
    }
}

struct FailoverStream {
    state: Arc<FailoverState>,
    index: usize,
    current: ModelStream,
    original_request: ModelRequest,
    cancel: CancelToken,
    emitted_text: String,
    emitted_tool_use: bool,
    done: bool,
}

impl FailoverStream {
    fn continuation_request(&self, model: &str) -> ModelRequest {
        let mut req = self.original_request.clone();
        req.model = model.to_string();
        if !self.emitted_text.is_empty() {
            req.messages
                .push(Message::assistant(vec![ContentBlock::text(
                    self.emitted_text.clone(),
                )]));
            req.messages.push(Message::user_text(
                "Continue seamlessly from where the previous response was interrupted without repeating any text already emitted.",
            ));
        }
        req
    }

    fn switch_after_outage(&mut self, initial_err: ModelError) -> Result<(), ModelError> {
        let failed_entry = &self.state.entries[self.index];
        self.state.record(
            failed_entry,
            self.state.entries.get(self.index + 1),
            &initial_err,
            true,
            None,
        );
        let mut last = initial_err;
        for next_idx in (self.index + 1)..self.state.entries.len() {
            let entry = &self.state.entries[next_idx];
            let req = self.continuation_request(&entry.model);
            let asked = Some(self.state.clock.now_ms());
            match entry
                .executor
                .complete(&req, &self.cancel)
                .and_then(prime_stream)
            {
                Ok(stream) => {
                    self.index = next_idx;
                    self.current = stream;
                    return Ok(());
                }
                Err(e) if e.fails_over() => {
                    self.state
                        .record(entry, self.state.entries.get(next_idx + 1), &e, true, asked);
                    last = e;
                }
                Err(other) => return Err(other),
            }
        }
        Err(last)
    }
}

impl Iterator for FailoverStream {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            match self.current.next() {
                None => {
                    self.done = true;
                    return None;
                }
                Some(Ok(event)) => {
                    match &event {
                        ModelEvent::TextDelta(t) => self.emitted_text.push_str(t),
                        ModelEvent::Block(ContentBlock::ToolUse { .. }) => {
                            self.emitted_tool_use = true;
                        }
                        ModelEvent::Stop(_) => self.done = true,
                        _ => {}
                    }
                    return Some(Ok(event));
                }
                Some(Err(e))
                    if e.fails_over()
                        && !self.cancel.is_cancelled()
                        && !self.emitted_tool_use
                        && self.index + 1 < self.state.entries.len() =>
                {
                    if let Err(final_err) = self.switch_after_outage(e) {
                        self.done = true;
                        return Some(Err(final_err));
                    }
                }
                Some(Err(e)) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

impl ModelExecutor for FailoverChain {
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        self.state
            .entries
            .first()?
            .executor
            .cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request.lane != self.state.lane {
            return Err(ModelError::Invalid(format!(
                "request lane `{}` does not match failover chain lane `{}`",
                request.lane, self.state.lane
            )));
        }
        let mut last: Option<ModelError> = None;
        for (i, entry) in self.state.entries.iter().enumerate() {
            let mut req = request.clone();
            req.model = entry.model.clone();
            let asked = Some(self.state.clock.now_ms());
            match entry.executor.complete(&req, cancel).and_then(prime_stream) {
                Ok(stream) => {
                    return Ok(Box::new(FailoverStream {
                        state: Arc::clone(&self.state),
                        index: i,
                        current: stream,
                        original_request: request.clone(),
                        cancel: cancel.clone(),
                        emitted_text: String::new(),
                        emitted_tool_use: false,
                        done: false,
                    }));
                }
                Err(mut e) if e.fails_over() => {
                    if let ModelError::SignInRefused { provider, .. } = &mut e {
                        provider.get_or_insert_with(|| entry.provider.clone());
                    }
                    self.state
                        .record(entry, self.state.entries.get(i + 1), &e, false, asked);
                    // A turn waits for a sign-in as long as it takes, asking the others meanwhile.
                    // Else the model that can be tried again soonest decides whether waiting helps.
                    let refused = |e: &ModelError| matches!(e, ModelError::SignInRefused { .. });
                    let rank =
                        |e: &ModelError| (!refused(e), !is_retryable(e), retry_after_hint_ms(e));
                    if last.as_ref().is_none_or(|held| rank(&e) <= rank(held)) {
                        last = Some(e);
                    }
                }
                Err(other) => return Err(other),
            }
        }
        Err(last.unwrap_or_else(|| ModelError::Invalid("failover chain has no entries".into())))
    }
}
