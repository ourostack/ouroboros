//! Tells the daemon, in plain words, when a sense's own checks find it broken and when it
//! recovers, so `ouro-v2 doctor` and `sense_status` read one source for every sense.
//!
//! A sense keeps its own counters (sends failing in a row, refused requests, failed mailbox
//! reads) and says what they mean with a problem sentence. [`HealthPublisher::publish`] turns
//! that into the Sense Protocol health the next heartbeat carries: `error` with the sentence,
//! or back to `running` once the problem clears. Only an `error` this publisher set is cleared,
//! so the SDK's own link errors are left alone.

use crate::{HealthStatus, SenseClient};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

#[derive(Debug, Default)]
pub struct HealthPublisher {
    client: OnceLock<Weak<SenseClient>>,
    /// Whether this publisher last told the daemon the sense is in `error`.
    erroring: Mutex<bool>,
}

impl HealthPublisher {
    pub fn new() -> Self {
        Self::default()
    }

    /// From now on, publishes over `client`. A second call is ignored.
    pub fn attach(&self, client: &Arc<SenseClient>) {
        let _ = self.client.set(Arc::downgrade(client));
    }

    /// Publishes the problem `problem` reads now: `Some(sentence)` is `error`, `None` is healthy.
    /// `problem` runs under this publisher's lock, so two updates can't land out of order; it
    /// must not call back into this publisher.
    pub fn publish(&self, problem: impl FnOnce() -> Option<String>) {
        let Some(client) = self.client.get().and_then(Weak::upgrade) else {
            return;
        };
        let mut erroring = self.erroring.lock().unwrap_or_else(PoisonError::into_inner);
        let problem = problem();
        let was = std::mem::replace(&mut *erroring, problem.is_some());
        match problem {
            Some(detail) => client.set_health(HealthStatus::Error, Some(&detail)),
            None if was => client.set_health(HealthStatus::Running, None),
            None => {}
        }
    }
}
