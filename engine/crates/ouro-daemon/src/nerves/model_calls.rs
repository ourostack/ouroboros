//! One log per turn, including the part that runs after an approval or a restart.

use ouro_arc::{ArcStore, ModelWake};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnError, TurnOutcome};
use ouro_core::{Clock, ModelCall, ModelCallLog, is_silent_reply};
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) struct TurnCalls {
    pub store: Arc<ArcStore>,
    pub clock: Arc<dyn Clock>,
    pub sink: Arc<dyn TelemetrySink>,
    pub redactor: Arc<SecretRedactor>,
    pub turn: String,
    pub session: String,
    pub requested_model: String,
    pub account: Option<String>,
    pub scheduled: Vec<ModelWake>,
    pub inline: Mutex<Vec<ModelWake>>,
}

impl TurnCalls {
    pub fn wakes(&self) -> Vec<ModelWake> {
        let mut wakes = self.scheduled.clone();
        wakes.extend(
            self.inline
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        wakes
    }

    pub fn restore(&mut self, history: &[ouro_core::Message]) {
        let delivered = !crate::resume::delivered(history, &self.turn).is_empty();
        if delivered {
            self.saved(self.store.note_model_call_outcome(&self.turn, true));
        }
        let scheduled = self.session.strip_prefix("scheduled:");
        if delivered || scheduled.is_some() {
            match self.store.turn_wakes(&self.turn, &self.session) {
                Ok(wakes) => {
                    for wake in wakes {
                        if scheduled == Some(wake.habit_id.as_str()) {
                            self.scheduled.push(wake);
                        } else if delivered && self.delivered_after(history, &wake) {
                            self.saved(self.store.note_inline_outcome(
                                &self.turn,
                                &self.session,
                                true,
                                Some(&wake),
                            ));
                        }
                    }
                }
                Err(error) => self.saved(Err(error)),
            }
        }
        if let Some(id) = scheduled
            && self.scheduled.is_empty()
            && let Some(monitor) = crate::heart::monitors::of(&self.store, id)
            && let Some(wake) = &monitor.wake
        {
            self.scheduled.push(ModelWake {
                habit_id: id.into(),
                wake_number: crate::heart::monitors::wake_number(&monitor),
                wake_ms: wake.at_ms,
            });
        }
    }

    fn delivered_after(&self, history: &[ouro_core::Message], wake: &ModelWake) -> bool {
        let head = crate::heart::monitors::wake_head(&wake.habit_id, wake.wake_number);
        let mut shown = false;
        for messages in crate::resume::attempts(history, &self.turn) {
            let later = if shown {
                messages
            } else {
                let Some(later) = crate::heart::monitors::after_wake(messages, &head) else {
                    continue;
                };
                shown = true;
                later
            };
            if !crate::deliveries(later).is_empty() {
                return true;
            }
        }
        false
    }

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
        let acted = !scheduled && !is_silent_reply(text);
        self.saved(self.store.note_model_call_outcome(&self.turn, acted));
        self.settle_inline(acted);
    }

    pub fn settle_inline(&self, acted: bool) {
        self.saved(
            self.store
                .note_inline_outcome(&self.turn, &self.session, acted, None),
        );
    }
}

impl ModelCallLog for TurnCalls {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn record(&self, mut call: ModelCall, ended_ms: Option<u64>) {
        if call.account.is_none() {
            call.account.clone_from(&self.account);
        }
        call.actual_model = call.actual_model.map(|model| self.redactor.redact(&model));
        self.saved(
            self.store.record_model_call(
                &self.turn,
                &self.session,
                call.requested_model
                    .as_deref()
                    .unwrap_or(&self.requested_model),
                &call,
                ended_ms,
                &self.wakes(),
            ),
        );
    }

    fn acted(&self) {
        self.saved(self.store.note_model_call_outcome(&self.turn, true));
        self.settle_inline(true);
    }
}
