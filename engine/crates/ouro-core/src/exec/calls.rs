//! Call accounting follows the turn's control handle, never the serialized prompt or a shared
//! provider. A retry or fallback owns its own stream, even when it replaces one partway through.

use super::{
    CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, OsRng, Usage,
    random_hex,
};
use std::sync::{Arc, Mutex, PoisonError};

/// Measurements reported by a provider, not zero-filled budget counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportedUsage {
    pub input_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_input_tokens: Option<u64>,
}

impl ReportedUsage {
    pub fn measured(&self) -> Option<Usage> {
        Some(Usage {
            input_tokens: self.input_tokens?,
            cache_read_tokens: self.cache_read_tokens?,
            cache_write_tokens: self.cache_write_tokens?,
            output_tokens: self.output_tokens?,
            ..Usage::default()
        })
    }

    /// The existing step budget needs numbers before every field is reported. This projection
    /// is not the call record: its missing measurements remain `None` above.
    pub fn budget_usage(&self) -> Usage {
        let cached = self.cache_read_tokens.unwrap_or(0);
        let written = self.cache_write_tokens.unwrap_or(0);
        Usage {
            input_tokens: self.input_tokens.unwrap_or_else(|| {
                self.total_input_tokens
                    .unwrap_or(0)
                    .saturating_sub(cached)
                    .saturating_sub(written)
            }),
            cache_read_tokens: cached,
            cache_write_tokens: written,
            output_tokens: self.output_tokens.unwrap_or(0),
            ..Usage::default()
        }
    }
}

impl From<Usage> for ReportedUsage {
    fn from(usage: Usage) -> Self {
        Self {
            input_tokens: Some(usage.input_tokens),
            cache_read_tokens: Some(usage.cache_read_tokens),
            cache_write_tokens: Some(usage.cache_write_tokens),
            output_tokens: Some(usage.output_tokens),
            total_input_tokens: usage
                .input_tokens
                .checked_add(usage.cache_read_tokens)
                .and_then(|n| n.checked_add(usage.cache_write_tokens)),
        }
    }
}

#[derive(Clone)]
pub struct ModelCall {
    pub started_ms: u64,
    pub requested_model: Option<String>,
    pub model: String,
    pub account: Option<String>,
    /// Local attempt id, available before the first byte of a reply.
    pub id: String,
    pub response_id: Option<String>,
    pub actual_model: Option<String>,
    pub usage: Option<ReportedUsage>,
}

pub trait ModelCallLog: Send + Sync {
    fn now_ms(&self) -> u64;
    fn record(&self, call: ModelCall, ended_ms: Option<u64>);
    fn acted(&self);
}

struct Scope {
    turn: Arc<super::TurnSignals>,
    log: Arc<dyn ModelCallLog>,
    account: Option<String>,
    requested_model: Option<String>,
    pending: Mutex<Option<ModelCall>>,
}

#[derive(Clone, Default)]
pub struct CallReport(Option<Arc<Scope>>);

impl std::fmt::Debug for CallReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallReport").finish_non_exhaustive()
    }
}

impl CallReport {
    /// Provider metadata and the latest cumulative usage, including on interrupted streams.
    pub fn response(&self, id: Option<&str>, model: Option<&str>, usage: Option<ReportedUsage>) {
        let Some(scope) = &self.0 else { return };
        let mut pending = scope.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(call) = pending.as_mut() else { return };
        let mut changed = false;
        if call.response_id.is_none()
            && let Some(id) = id.filter(|s| !s.trim().is_empty())
        {
            call.response_id = Some(id.into());
            changed = true;
        }
        if let Some(model) = model.filter(|s| !s.trim().is_empty())
            && call.actual_model.as_deref() != Some(model)
        {
            call.actual_model = Some(model.into());
            changed = true;
        }
        if usage.is_some() && call.usage != usage {
            call.usage = usage;
            changed = true;
        }
        if changed && !scope.turn.is_abandoned() {
            scope.log.record(call.clone(), None);
        }
    }
}

/// Owned by the stream, so even a refusal, cancellation or early drop closes the call once.
pub struct Recording {
    report: CallReport,
    streamed: Option<Usage>,
}

impl Recording {
    pub fn report(&self) -> CallReport {
        self.report.clone()
    }

    pub fn stream(mut self, stream: ModelStream) -> ModelStream {
        if self.report.0.as_ref().is_none_or(|scope| {
            scope
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        }) {
            return stream;
        }
        Box::new(stream.inspect(move |event| match event {
            Ok(ModelEvent::Usage(usage)) => self.streamed.get_or_insert_default().add(usage),
            // A fallback can start before the previous stream is dropped.
            Err(_) | Ok(ModelEvent::Stop(_)) => self.finish(),
            _ => {}
        }))
    }

    fn finish(&mut self) {
        let Some(scope) = self.report.0.take() else {
            return;
        };
        let pending = scope
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut call) = pending
            && !scope.turn.is_abandoned()
        {
            call.usage = call.usage.or_else(|| self.streamed.map(Into::into));
            scope.log.record(call, Some(scope.log.now_ms()));
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.finish();
    }
}

impl CancelToken {
    /// A read may outlive its turn without losing the turn's accounting.
    pub fn look_from(&self, granted: bool) -> Self {
        Self::for_look(granted).with_owning_model_calls(self)
    }

    pub(super) fn with_owning_model_calls(self, owner: &Self) -> Self {
        match &owner.2.0 {
            Some(scope) => self.with_model_calls(scope.log.clone()),
            None => self,
        }
    }

    /// Background work has its own log only when no owning turn supplied one.
    pub fn with_default_model_calls(self, log: Arc<dyn ModelCallLog>) -> Self {
        if self.2.0.is_some() {
            self
        } else {
            self.with_model_calls(log)
        }
    }

    pub fn with_model_calls(mut self, log: Arc<dyn ModelCallLog>) -> Self {
        self.2 = CallReport(Some(Arc::new(Scope {
            turn: self.0.clone(),
            log,
            account: None,
            requested_model: None,
            pending: Mutex::default(),
        })));
        self
    }

    pub fn acted(&self) {
        if let Some(scope) = &self.2.0
            && !self.is_abandoned()
        {
            scope.log.acted();
        }
    }

    /// A wrapper that never dispatched this request must not leave a provisional call behind.
    pub fn skip_model_call(&self) {
        if let Some(scope) = &self.2.0 {
            scope
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
    }

    /// A real adapter records at dispatch. Its sign-in checks and model listings are not calls.
    pub fn for_provider(&self, account: &str) -> Self {
        let mut routed = self.clone();
        if let Some(scope) = &self.2.0 {
            self.skip_model_call();
            routed.2 = CallReport(Some(Arc::new(Scope {
                turn: scope.turn.clone(),
                log: scope.log.clone(),
                account: Some(account.into()),
                requested_model: scope.requested_model.clone(),
                pending: Mutex::default(),
            })));
        }
        routed
    }

    pub fn call_model(
        &self,
        model: &dyn ModelExecutor,
        request: &ModelRequest,
        account: Option<&str>,
    ) -> Result<ModelStream, ModelError> {
        if self.2.0.is_none() {
            return model.complete(request, self);
        }
        let recording = self.recording(&request.model, None, account);
        let mut child = self.clone();
        child.2 = recording.report();
        let stream = model.complete(request, &child)?;
        Ok(recording.stream(stream))
    }

    /// Called at the wire boundary, after authentication and routing. A process may die before
    /// the provider answers, so keep the start and any reported usage before the stream ends.
    pub fn dispatch_model(
        &self,
        model: &str,
        requested: Option<&str>,
        account: Option<&str>,
    ) -> Recording {
        let recording = self.recording(model, requested, account);
        if let Some(scope) = &recording.report.0
            && !self.is_abandoned()
            && let Some(call) = scope
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            scope.log.record(call.clone(), None);
        }
        recording
    }

    fn recording(&self, model: &str, requested: Option<&str>, account: Option<&str>) -> Recording {
        let Some(parent) = &self.2.0 else {
            return Recording {
                report: CallReport::default(),
                streamed: None,
            };
        };
        // Only the innermost executor attempted a call. Never record a second row for the
        // retry loop, the failover chain or the sign-in that handed the attempt to it.
        self.skip_model_call();
        let account = account.or(parent.account.as_deref()).map(str::to_owned);
        let requested_model = requested
            .or(parent.requested_model.as_deref())
            .unwrap_or(model);
        let scope = Arc::new(Scope {
            turn: parent.turn.clone(),
            log: Arc::clone(&parent.log),
            account: account.clone(),
            requested_model: Some(requested_model.into()),
            pending: Mutex::new(Some(ModelCall {
                started_ms: parent.log.now_ms(),
                requested_model: Some(requested_model.into()),
                model: model.into(),
                account,
                id: random_hex(&OsRng, 16),
                response_id: None,
                actual_model: None,
                usage: None,
            })),
        });
        Recording {
            report: CallReport(Some(scope)),
            streamed: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Log {
        calls: Mutex<Vec<ModelCall>>,
        acted: AtomicBool,
    }

    impl ModelCallLog for Log {
        fn now_ms(&self) -> u64 {
            1
        }

        fn record(&self, call: ModelCall, _: Option<u64>) {
            self.calls.lock().unwrap().push(call);
        }

        fn acted(&self) {
            self.acted.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_detached_change_keeps_its_owning_calls_and_activity() {
        let log = Arc::new(Log::default());
        let owner = CancelToken::new().with_model_calls(log.clone());
        let change = owner.for_call(true).for_change();
        owner.cancel();
        assert!(!change.is_cancelled());
        let recording = change.dispatch_model("tried", Some("wanted"), Some("fictional-account"));
        recording.report().response(
            Some("fictional-response"),
            Some("answered"),
            Some(
                Usage {
                    input_tokens: 12,
                    output_tokens: 3,
                    ..Usage::default()
                }
                .into(),
            ),
        );
        change.acted();
        drop(recording.stream(Box::new(std::iter::empty())));
        let calls = log.calls.lock().unwrap();
        let call = calls
            .last()
            .expect("the detached change lost its owning model call");
        assert_eq!(call.requested_model.as_deref(), Some("wanted"));
        assert_eq!(call.model, "tried");
        assert_eq!(call.actual_model.as_deref(), Some("answered"));
        assert_eq!(call.usage.unwrap().input_tokens, Some(12));
        assert_eq!(call.usage.unwrap().cache_read_tokens, Some(0));
        assert_eq!(call.usage.unwrap().output_tokens, Some(3));
        assert!(log.acted.load(Ordering::SeqCst));
    }
}
