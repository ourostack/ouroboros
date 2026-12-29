//! Replaying a turn the model could not answer, without waiting for its sense to reconnect.
//!
//! When the model is unreachable, a turn goes back to `pending` and the person hears "I'll
//! pick this up when it's back". The host keeps that promise itself: it books the turn for
//! another attempt after a widening wait ([`OutageReplayPolicy::backoff_ms`]) and replays it
//! once the wait is over, through the sense that brought it, which may have stayed connected
//! all along. [`crate::host::Host::poll_outage_replays`] lists what holds a replay back. A
//! reconnect still replays every pending turn of its sense at once, as before.
//!
//! Waits are measured on the host's clock, so a test with a manual clock replays a turn the
//! moment it moves the clock past the wait and polls. The host also polls on a small thread of
//! its own, every [`OutageReplayPolicy::tick`] while any turn waits: the thread starts the
//! first time a turn waits, sleeps while none does, and stops with the host. The same thread
//! settles answers left unconfirmed while their sense stays connected
//! ([`crate::host::Host::sweep_stuck_outbound`]), while any may be.

use crate::link::lock;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// When the host replays turns the model could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutageReplayPolicy {
    /// How long a turn waits before each replay, counted from the attempt that failed: the
    /// first replay waits `backoff_ms[0]`, the second `backoff_ms[1]`, and the last wait
    /// repeats. `HostConfig::max_turn_attempts` bounds the attempts in a
    /// row that finish no step. An empty list turns
    /// these replays off: such turns wait for their sense to reconnect.
    pub backoff_ms: Vec<u64>,
    /// How often the host's own thread looks for replays that are due, while any turn waits.
    /// `None` starts no thread, leaving replays to callers of
    /// [`crate::host::Host::poll_outage_replays`].
    pub tick: Option<Duration>,
}

impl Default for OutageReplayPolicy {
    /// Waits of 15 seconds, then 1 minute, then 4 minutes, checked every second.
    fn default() -> Self {
        Self {
            backoff_ms: vec![15_000, 60_000, 240_000],
            tick: Some(Duration::from_secs(1)),
        }
    }
}

impl OutageReplayPolicy {
    /// How long a turn waits before its next replay once its `attempt`th attempt (counting
    /// from 1) has failed. `None` when replay is off.
    pub fn wait_after(&self, attempt: u32) -> Option<u64> {
        let step = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);
        self.backoff_ms
            .get(step)
            .or_else(|| self.backoff_ms.last())
            .copied()
    }
}

/// A turn booked for replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Booking {
    /// The sense the turn came through: it replays only while that sense is connected.
    pub sense_id: String,
    /// When its wait is over, on the host's clock.
    pub due_ms: u64,
    /// Tells this booking from a later one for the same turn.
    seq: u64,
}

/// The turns waiting to be replayed, and the thread that looks for the ones that are due.
pub(crate) struct Replays {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// Something the store failed at, to be tried again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Retry {
    /// Failures in a row.
    pub failures: u32,
    /// Not before this, on the host's clock.
    pub due_ms: u64,
    /// Tells this one from a later one for the same sense.
    seq: u64,
}

impl Retry {
    pub(crate) fn new(failures: u32, due_ms: u64) -> Self {
        Self {
            failures,
            due_ms,
            seq: 0,
        }
    }
}

#[derive(Default)]
struct State {
    booked: HashMap<String, Booking>,
    /// The claim of the turns that are due. One claim takes them all, so they wait together.
    claim: Retry,
    /// Senses whose unfinished turns couldn't be listed when they connected.
    recoveries: HashMap<String, Retry>,
    /// How often in a row the store failed on a turn waiting to run again, before it started.
    failures: HashMap<String, u32>,
    seq: u64,
    stopped: bool,
    /// An answer may be left unconfirmed: keep looking even while no turn waits.
    sweeping: bool,
    /// Counts requests to sweep, so a sweep that ends never clears a request made during it.
    sweep_requests: u64,
}

impl Shared {
    fn halt(&self) {
        lock(&self.state).stopped = true;
        self.wake.notify_all();
    }

    /// Sleeps while no turn waits, then for one `tick`; false once the host stops.
    fn next_look(&self, tick: Duration) -> bool {
        let state = lock(&self.state);
        let state = self
            .wake
            .wait_while(state, |s| {
                !s.stopped && s.booked.is_empty() && s.recoveries.is_empty() && !s.sweeping
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.stopped {
            return false;
        }
        let (state, _) = self
            .wake
            .wait_timeout_while(state, tick, |s| !s.stopped)
            .unwrap_or_else(PoisonError::into_inner);
        !state.stopped
    }
}

impl Replays {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::default(),
            thread: Mutex::new(None),
        }
    }

    /// Starts the thread that calls `poll` every `tick` while any turn waits, unless it runs
    /// already or the host has stopped. It ends when `poll` returns false (the host is gone)
    /// or [`Replays::stop`] is called.
    pub(crate) fn start_once(
        &self,
        tick: Duration,
        mut poll: impl FnMut() -> bool + Send + 'static,
    ) -> std::io::Result<()> {
        let mut thread = lock(&self.thread);
        if thread.is_some() || lock(&self.shared.state).stopped {
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("ouro-outage-replay".into())
            .spawn(move || while shared.next_look(tick) && poll() {})?;
        *thread = Some(handle);
        Ok(())
    }

    /// Asks the thread to keep looking, even while no turn waits, for answers left
    /// unconfirmed.
    pub(crate) fn request_sweep(&self) {
        let mut state = lock(&self.shared.state);
        state.sweeping = true;
        state.sweep_requests += 1;
        self.shared.wake.notify_all();
    }

    /// Requests so far; a sweep reads it before it starts and hands it to [`Self::end_sweep`].
    pub(crate) fn sweep_requests(&self) -> u64 {
        lock(&self.shared.state).sweep_requests
    }

    /// Ends a sweep that began after `requests`: the thread keeps looking if anything still
    /// waits or another request came in meanwhile.
    pub(crate) fn end_sweep(&self, requests: u64, waiting: bool) {
        let mut state = lock(&self.shared.state);
        state.sweeping = waiting || state.sweep_requests != requests;
    }

    /// Stops the thread for good and waits for any poll it is running to finish.
    pub(crate) fn stop(&self) {
        self.shared.halt();
        let Some(handle) = lock(&self.thread).take() else {
            return;
        };
        if handle.thread().id() != std::thread::current().id() {
            let _ = handle.join();
        }
    }

    /// Books `key` to replay through `sense_id` once `due_ms` has passed, in place of any
    /// booking it had.
    pub(crate) fn book(&self, key: &str, sense_id: &str, due_ms: u64) {
        let mut state = lock(&self.shared.state);
        state.seq += 1;
        let booking = Booking {
            sense_id: sense_id.into(),
            due_ms,
            seq: state.seq,
        };
        let was_idle = state.booked.is_empty();
        state.booked.insert(key.into(), booking);
        if was_idle {
            self.shared.wake.notify_all();
        }
    }

    /// The claim of the turns that are due, as it stands after its last failures.
    pub(crate) fn claim(&self) -> Retry {
        lock(&self.shared.state).claim
    }

    /// Notes how the last claim went: when to try again, or the default once it worked.
    pub(crate) fn set_claim(&self, claim: Retry) {
        lock(&self.shared.state).claim = claim;
    }

    /// The senses whose unfinished turns are still to be listed.
    pub(crate) fn recoveries(&self) -> Vec<(String, Retry)> {
        let state = lock(&self.shared.state);
        (state.recoveries.iter())
            .map(|(sense, retry)| (sense.clone(), *retry))
            .collect()
    }

    pub(crate) fn recovery(&self, sense_id: &str) -> Retry {
        let state = lock(&self.shared.state);
        state.recoveries.get(sense_id).copied().unwrap_or_default()
    }

    pub(crate) fn book_recovery(&self, sense_id: &str, mut retry: Retry) {
        let mut state = lock(&self.shared.state);
        state.seq += 1;
        retry.seq = state.seq;
        state.recoveries.insert(sense_id.into(), retry);
        self.shared.wake.notify_all();
    }

    /// Drops the sense's booking only if it is still `retry`: a handshake may just have booked
    /// a new one.
    pub(crate) fn drop_recovery(&self, sense_id: &str, retry: Retry) {
        let mut state = lock(&self.shared.state);
        if state.recoveries.get(sense_id) == Some(&retry) {
            state.recoveries.remove(sense_id);
        }
    }

    /// Counts a store failure on `key`, and returns how many there have been in a row.
    pub(crate) fn failed(&self, key: &str) -> u32 {
        let mut state = lock(&self.shared.state);
        let failures = state.failures.entry(key.into()).or_default();
        *failures = failures.saturating_add(1);
        *failures
    }

    /// The store works for `key` again.
    pub(crate) fn recovered(&self, key: &str) {
        lock(&self.shared.state).failures.remove(key);
    }

    pub(crate) fn booking(&self, key: &str) -> Option<Booking> {
        lock(&self.shared.state).booked.get(key).cloned()
    }

    /// The bookings whose wait is over at `now_ms`. They stay booked until removed.
    pub(crate) fn due(&self, now_ms: u64) -> Vec<(String, Booking)> {
        lock(&self.shared.state)
            .booked
            .iter()
            .filter(|(_, b)| b.due_ms <= now_ms)
            .map(|(k, b)| (k.clone(), b.clone()))
            .collect()
    }

    /// Removes `key`'s booking, whichever it is.
    pub(crate) fn remove(&self, key: &str) {
        lock(&self.shared.state).booked.remove(key);
    }

    /// Removes `key`'s booking only if it is still `booking`, never a later one.
    pub(crate) fn remove_if_unchanged(&self, key: &str, booking: &Booking) {
        let mut state = lock(&self.shared.state);
        if state.booked.get(key).is_some_and(|b| b.seq == booking.seq) {
            state.booked.remove(key);
        }
    }
}

impl Drop for Replays {
    fn drop(&mut self) {
        // Never joined here: the host's last handle may be the one its own thread holds.
        self.shared.halt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_recovery_leaves_one_booked_since() {
        let replays = Replays::new();
        replays.book_recovery("chat", Retry::new(1, 5));
        let seen = replays.recovery("chat");
        // The sense comes back, and its handshake can't list the turns either.
        replays.book_recovery("chat", Retry::new(1, 5));
        replays.drop_recovery("chat", seen);
        assert_eq!(replays.recoveries().len(), 1);
        replays.drop_recovery("chat", replays.recovery("chat"));
        assert!(replays.recoveries().is_empty());
    }
}
