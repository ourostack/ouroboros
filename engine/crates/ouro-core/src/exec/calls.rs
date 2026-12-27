//! Call accounting follows the turn's control handle, never the serialized prompt or a shared
//! provider. A retry or fallback owns its own stream, even when it replaces one partway through.

use super::{
    CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, OsRng, Usage,
    random_hex,
};
use std::sync::{Arc, Mutex, PoisonError};

pub struct ModelCall {
    pub started_ms: u64,
    pub model: String,
    pub account: Option<String>,
    /// Provider response id, or a local id when the provider did not supply one.
    pub id: String,
    pub actual_model: Option<String>,
    pub usage: Option<Usage>,
}

pub trait ModelCallLog: Send + Sync {
    fn now_ms(&self) -> u64;
    fn record(&self, call: ModelCall);
    fn acted(&self);
}

struct Scope {
    log: Arc<dyn ModelCallLog>,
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
    pub fn response(&self, id: Option<&str>, model: Option<&str>, usage: Option<Usage>) {
        let Some(scope) = &self.0 else { return };
        let mut pending = scope.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(call) = pending.as_mut() else { return };
        if call.id.is_empty()
            && let Some(id) = id.filter(|s| !s.trim().is_empty())
        {
            call.id = id.into();
        }
        if let Some(model) = model.filter(|s| !s.trim().is_empty())
            && call.actual_model.as_deref() != Some(model)
        {
            call.actual_model = Some(model.into());
        }
        if usage.is_some() {
            call.usage = usage;
        }
    }
}

/// Owned by the stream, so even a refusal, cancellation or early drop closes the call once.
struct Recording {
    scope: Arc<Scope>,
    streamed: Option<Usage>,
}

impl Recording {
    fn finish(&mut self) {
        let pending = self
            .scope
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut call) = pending {
            if call.id.is_empty() {
                call.id = random_hex(&OsRng, 16);
            }
            call.usage = self.streamed.or(call.usage);
            self.scope.log.record(call);
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.finish();
    }
}

impl CancelToken {
    pub fn with_model_calls(mut self, log: Arc<dyn ModelCallLog>) -> Self {
        self.1 = CallReport(Some(Arc::new(Scope {
            log,
            pending: Mutex::default(),
        })));
        self
    }

    pub fn call_report(&self) -> CallReport {
        self.1.clone()
    }

    pub fn acted(&self) {
        if let Some(scope) = &self.1.0 {
            scope.log.acted();
        }
    }

    pub fn call_model(
        &self,
        model: &dyn ModelExecutor,
        request: &ModelRequest,
        account: Option<&str>,
    ) -> Result<ModelStream, ModelError> {
        let Some(parent) = &self.1.0 else {
            return model.complete(request, self);
        };
        // Only the innermost executor attempted a call. Never record a second row for the
        // retry loop, the failover chain or the sign-in that handed the attempt to it.
        parent
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let scope = Arc::new(Scope {
            log: Arc::clone(&parent.log),
            pending: Mutex::new(Some(ModelCall {
                started_ms: parent.log.now_ms(),
                model: request.model.clone(),
                account: account.map(str::to_owned),
                id: String::new(),
                actual_model: None,
                usage: None,
            })),
        });
        let mut child = self.clone();
        child.1 = CallReport(Some(Arc::clone(&scope)));
        let mut recording = Recording {
            scope,
            streamed: None,
        };
        let stream = model.complete(request, &child)?;
        if recording
            .scope
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
        {
            return Ok(stream);
        }
        Ok(Box::new(stream.inspect(move |event| {
            match event {
                Ok(ModelEvent::Usage(usage)) => {
                    recording.streamed.get_or_insert_default().add(usage)
                }
                // A fallback can start before the previous stream is dropped.
                Err(_) | Ok(ModelEvent::Stop(_)) => recording.finish(),
                _ => {}
            }
        })))
    }
}
