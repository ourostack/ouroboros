//! Calls the sense places: who it dialed and why, and what became of each call. Twilio answers
//! an outbound call by fetching `/incoming` (with `Direction=outbound-api`), so it lands on the
//! same admission, media stream and model session as an incoming call; this only remembers
//! which calls the sense placed, so no other call on the account is admitted as one of ours.

use crate::handler::lock;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long Twilio lets the phone ring before it gives up (`no-answer`).
pub const RING_SECONDS: u32 = 30;
/// How long placing a call waits to learn whether it was answered: the ring time and a margin,
/// inside the host's 60-second action deadline.
pub const OUTCOME_WAIT: Duration = Duration::from_secs(45);
/// How long a placed call is remembered, for a retried request and a late status callback.
const KEEP_MS: u64 = 10 * 60 * 1000;

/// A call Twilio accepted to dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedCall {
    pub call_sid: String,
    /// The caller ID it rings from.
    pub from: String,
}

/// What became of a placed call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialOutcome {
    Ringing,
    Answered,
    /// Twilio's final status for a call that never reached the media stream: `no-answer`,
    /// `busy`, `failed` or `canceled` (`completed` here means it was answered but the stream
    /// never started, which is reported as `failed`).
    NotAnswered(String),
}

impl DialOutcome {
    pub fn as_str(&self) -> &str {
        match self {
            DialOutcome::Ringing => "ringing",
            DialOutcome::Answered => "answered",
            DialOutcome::NotAnswered(status) => status,
        }
    }
}

struct Dialed {
    placed: PlacedCall,
    to: String,
    purpose: Option<String>,
    key: Option<String>,
    placed_at_ms: u64,
    outcome: DialOutcome,
}

#[derive(Default)]
pub struct Dialer {
    calls: Mutex<HashMap<String, Dialed>>,
    changed: Condvar,
}

impl Dialer {
    /// The call already placed for request `key`, if any.
    pub fn placed_for(&self, key: &str) -> Option<String> {
        lock(&self.calls)
            .iter()
            .find(|(_, d)| d.key.as_deref() == Some(key))
            .map(|(sid, _)| sid.clone())
    }

    pub fn record(
        &self,
        placed: PlacedCall,
        to: &str,
        purpose: Option<String>,
        key: Option<String>,
        now_ms: u64,
    ) {
        let mut calls = lock(&self.calls);
        calls.retain(|_, d| now_ms.saturating_sub(d.placed_at_ms) < KEEP_MS);
        calls.insert(
            placed.call_sid.clone(),
            Dialed {
                placed,
                to: to.into(),
                purpose,
                key,
                placed_at_ms: now_ms,
                outcome: DialOutcome::Ringing,
            },
        );
    }

    /// Whether the sense placed this call and it is still waiting to be answered.
    pub fn is_ringing(&self, call_sid: &str) -> bool {
        lock(&self.calls)
            .get(call_sid)
            .is_some_and(|d| d.outcome == DialOutcome::Ringing)
    }

    /// The call was answered and its media stream admitted: returns who was called and why.
    pub fn answered(&self, call_sid: &str) -> Option<(String, Option<String>)> {
        let mut calls = lock(&self.calls);
        let d = calls.get_mut(call_sid)?;
        d.outcome = DialOutcome::Answered;
        self.changed.notify_all();
        Some((d.to.clone(), d.purpose.clone()))
    }

    /// Twilio's final status for a placed call. Only a call still ringing takes it.
    pub fn finished(&self, call_sid: &str, status: &str) {
        let mut calls = lock(&self.calls);
        if let Some(d) = calls
            .get_mut(call_sid)
            .filter(|d| d.outcome == DialOutcome::Ringing)
        {
            let status = if status == "completed" {
                "failed"
            } else {
                status
            };
            d.outcome = DialOutcome::NotAnswered(status.into());
            self.changed.notify_all();
        }
    }

    /// Waits up to `timeout` for the call to stop ringing, and describes it.
    pub fn wait_outcome(&self, call_sid: &str, timeout: Duration) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        let mut calls = lock(&self.calls);
        loop {
            let d = calls.get(call_sid)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if d.outcome != DialOutcome::Ringing || left.is_zero() {
                return Some(json!({
                    "call_id": call_sid,
                    "to": d.to,
                    "from": d.placed.from,
                    "outcome": d.outcome.as_str(),
                }));
            }
            calls = self
                .changed
                .wait_timeout(calls, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}
