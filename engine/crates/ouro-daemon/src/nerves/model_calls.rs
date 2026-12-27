//! One log per turn, including the part that runs after an approval or a restart.

use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnError, TurnOutcome};
use ouro_core::{Clock, ModelCall, ModelCallLog, is_silent_reply};
use std::sync::Arc;

pub(crate) struct TurnCalls {
    pub store: Arc<ArcStore>,
    pub clock: Arc<dyn Clock>,
    pub sink: Arc<dyn TelemetrySink>,
    pub redactor: Arc<SecretRedactor>,
    pub turn: String,
    pub session: String,
    pub requested_model: String,
    pub account: Option<String>,
}

impl TurnCalls {
    // Accounting must not make the host retry an already executed action.
    fn saved(&self, result: ouro_arc::Result<()>) {
        if let Err(error) = result {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "model_usage_not_saved",
                    Level::Warn,
                    self.now_ms(),
                )
                .attr("session_id", self.session.as_str())
                .attr("error", error.to_string()),
            );
        }
    }

    pub fn finish(&self, result: &Result<TurnOutcome, TurnError>) {
        if let Ok(TurnOutcome::Completed { text, .. }) = result {
            self.replied(text);
        }
    }

    pub fn replied(&self, text: &str) {
        // A schedule's final text goes to its receipt. Only a successful action reaches outside.
        let scheduled =
            self.session.starts_with("scheduled:") || self.session.starts_with("habit:");
        self.saved(
            self.store
                .note_model_call_outcome(&self.turn, !scheduled && !is_silent_reply(text)),
        );
    }
}

impl ModelCallLog for TurnCalls {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn record(&self, mut call: ModelCall) {
        if call.account.is_none() {
            call.account.clone_from(&self.account);
        }
        call.actual_model = call.actual_model.map(|model| self.redactor.redact(&model));
        self.saved(self.store.record_model_call(
            &self.turn,
            &self.session,
            &self.requested_model,
            &call,
            self.now_ms(),
        ));
    }

    fn acted(&self) {
        self.saved(self.store.note_model_call_outcome(&self.turn, true));
    }
}
