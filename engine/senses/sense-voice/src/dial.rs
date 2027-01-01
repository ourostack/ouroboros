//! Calls the sense places: who it dialed and why, and what became of each call. Twilio answers
//! an outbound call by fetching `/incoming` (with `Direction=outbound-api`), so it lands on the
//! same admission, media stream and model session as an incoming call; this only remembers
//! which calls the sense placed, so no other call on the account is admitted as one of ours.

use crate::handler::lock;
use ouro_sense_sdk::RpcError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long Twilio lets the phone ring before it gives up (`no-answer`).
pub const RING_SECONDS: u32 = 30;
/// The ring time and a margin for dialing and its result. The public route check has its own
/// bounded allowance so it does not shorten that window.
pub const OUTCOME_WAIT: Duration = Duration::from_secs(45);
/// How long a placed call is remembered, for a retried request and a late status callback.
const KEEP_MS: u64 = 10 * 60 * 1000;
/// Status callbacks kept for calls not yet recorded (Twilio can call back before its reply to
/// the dial request is read).
const EARLY_MAX: usize = 64;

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
    /// `busy`, `failed` or `canceled`, or `hung-up` when Twilio says `completed` (they picked
    /// up and hung up before the stream started).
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

    fn finished(status: &str) -> Self {
        DialOutcome::NotAnswered(if status == "completed" {
            "hung-up".into()
        } else {
            status.into()
        })
    }
}

/// A call the sense placed that someone picked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub to: String,
    pub purpose: Option<String>,
    /// The first words the agent gave with its request.
    pub opening: Option<String>,
}

struct Dialed {
    placed: PlacedCall,
    to: String,
    purpose: Option<String>,
    opening: Option<String>,
    key: Option<String>,
    placed_at_ms: u64,
    outcome: DialOutcome,
}

impl Dialed {
    fn describe(&self) -> Value {
        json!({
            "call_id": self.placed.call_sid,
            "to": self.to,
            "from": self.placed.from,
            "outcome": self.outcome.as_str(),
        })
    }
}

#[derive(Default)]
struct Book {
    calls: HashMap<String, Dialed>,
    early: HashMap<String, String>,
}

#[derive(Default)]
pub struct Dialer {
    book: Mutex<Book>,
    changed: Condvar,
    /// Held while a call is dialed, so two requests for the same call can't both dial.
    placing: Mutex<()>,
}

impl Dialer {
    /// The call to reuse instead of dialing: one request `key` already placed, or one to `to`
    /// that is still ringing, so a retry never rings the same phone twice.
    pub fn reusable(&self, key: Option<&str>, to: &str) -> Option<String> {
        lock(&self.book)
            .calls
            .iter()
            .find(|(_, d)| {
                (key.is_some() && d.key.as_deref() == key)
                    || (d.to == to && d.outcome == DialOutcome::Ringing)
            })
            .map(|(sid, _)| sid.clone())
    }

    /// Reuses a call (see [`Dialer::reusable`]) or dials with `dial` and records the call.
    /// Returns its call SID and whether this request dialed it.
    pub fn place(
        &self,
        to: &str,
        purpose: Option<String>,
        opening: Option<String>,
        key: Option<String>,
        now_ms: impl FnOnce() -> u64,
        dial: impl FnOnce() -> Result<PlacedCall, RpcError>,
    ) -> Result<(String, bool), RpcError> {
        let _placing = lock(&self.placing);
        if let Some(sid) = self.reusable(key.as_deref(), to) {
            return Ok((sid, false));
        }
        let placed = dial()?;
        let sid = placed.call_sid.clone();
        self.record(placed, to, purpose, opening, key, now_ms());
        Ok((sid, true))
    }

    pub fn record(
        &self,
        placed: PlacedCall,
        to: &str,
        purpose: Option<String>,
        opening: Option<String>,
        key: Option<String>,
        now_ms: u64,
    ) {
        let mut book = lock(&self.book);
        book.calls
            .retain(|_, d| now_ms.saturating_sub(d.placed_at_ms) < KEEP_MS);
        let outcome = match book.early.remove(&placed.call_sid) {
            Some(status) => DialOutcome::finished(&status),
            None => DialOutcome::Ringing,
        };
        book.calls.insert(
            placed.call_sid.clone(),
            Dialed {
                placed,
                to: to.into(),
                purpose,
                opening,
                key,
                placed_at_ms: now_ms,
                outcome,
            },
        );
        self.changed.notify_all();
    }

    /// Whether the sense placed this call and it is still waiting to be answered.
    pub fn is_ringing(&self, call_sid: &str) -> bool {
        lock(&self.book)
            .calls
            .get(call_sid)
            .is_some_and(|d| d.outcome == DialOutcome::Ringing)
    }

    /// How many calls placed here are ringing.
    pub fn ringing(&self, now_ms: u64) -> usize {
        let rings = |d: &&Dialed| {
            d.outcome == DialOutcome::Ringing
                && now_ms.saturating_sub(d.placed_at_ms) < OUTCOME_WAIT.as_millis() as u64
        };
        lock(&self.book).calls.values().filter(rings).count()
    }

    /// The call was answered and its media stream admitted: returns who was called, why, and what
    /// to open with.
    pub fn answered(&self, call_sid: &str) -> Option<Answered> {
        let mut book = lock(&self.book);
        let d = book.calls.get_mut(call_sid)?;
        d.outcome = DialOutcome::Answered;
        self.changed.notify_all();
        Some(Answered {
            to: d.to.clone(),
            purpose: d.purpose.clone(),
            opening: d.opening.clone(),
        })
    }

    /// Twilio's final status for a placed call. Only a call still ringing takes it; one not
    /// recorded yet keeps it until it is.
    pub fn finished(&self, call_sid: &str, status: &str) {
        let mut book = lock(&self.book);
        match book.calls.get_mut(call_sid) {
            Some(d) if d.outcome == DialOutcome::Ringing => {
                d.outcome = DialOutcome::finished(status);
                self.changed.notify_all();
            }
            Some(_) => {}
            None => {
                if book.early.len() >= EARLY_MAX {
                    book.early.clear();
                }
                book.early.insert(call_sid.into(), status.into());
            }
        }
    }

    /// Waits for a call being dialed now to have its call SID, or to have failed.
    pub fn wait_dialed(&self) {
        drop(lock(&self.placing));
    }

    /// The call `which` picks out by its SID and the key it was asked for under, if nobody
    /// answered it: what became of it, with that key.
    pub fn unanswered(&self, which: impl Fn(&str, Option<&str>) -> bool) -> Option<Value> {
        let book = lock(&self.book);
        let mut calls = book.calls.iter();
        let (_, d) = calls.find(|(sid, d)| which(sid, d.key.as_deref()))?;
        (d.outcome != DialOutcome::Answered).then(|| {
            let mut call = d.describe();
            call["key"] = json!(d.key);
            call
        })
    }

    /// Waits until `deadline` for the call to stop ringing, and describes it.
    pub fn wait_outcome(&self, call_sid: &str, deadline: Instant) -> Option<Value> {
        let mut book = lock(&self.book);
        loop {
            let d = book.calls.get(call_sid)?;
            let left = deadline.saturating_duration_since(Instant::now());
            if d.outcome != DialOutcome::Ringing || left.is_zero() {
                return Some(d.describe());
            }
            book = self
                .changed
                .wait_timeout(book, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}
