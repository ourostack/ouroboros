//! Runs a chat's turn on a thread of its own, so one that has died can be left behind.
//!
//! A turn has died when nothing in it is alive (see [`Alive`]) and it has stood still for
//! [`crate::config::HostConfig::stall_ms`], or for [`crate::config::HostConfig::ready_stall_ms`]
//! in one step of getting ready to ask its model. A thread can't be stopped from outside, so the
//! host walks away from it and the turn goes on from its last saved step in a new attempt.

use super::Host;
use crate::runner::TurnRunner;
use ouro_core::exec::{Alive, CancelToken};
use ouro_core::telemetry::Level;
use serde_json::json;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

impl Host {
    /// Runs `turn`, showing with `show` each piece it writes before it writes the next. An error
    /// is a turn that died: how long it had stood still. One with `patience` is left as soon as it
    /// has stood still or only waited that long with no command or helper at work.
    pub(super) fn watched<T: Send + 'static>(
        &self,
        cancel: &CancelToken,
        patience: Option<Duration>,
        turn: impl FnOnce(&dyn TurnRunner, &mut dyn FnMut(&str)) -> T + Send + 'static,
        mut show: impl FnMut(&str),
    ) -> Result<T, Duration> {
        let config = &self.inner.config;
        let limit = Duration::from_millis(config.stall_ms.max(1));
        let ready_limit = Duration::from_millis(config.ready_stall_ms.max(1));
        // 1 s: this lane 12-27, ouroboros#3801, small beside the 3 minutes it measures; a guess.
        let look = (limit / 4).min(Duration::from_secs(1));
        let (says, said) = channel();
        let runner = Arc::clone(&self.inner.runner);
        let running = std::thread::spawn(move || {
            ouro_core::panics::catch(|| {
                turn(runner.as_ref(), &mut |words: &str| {
                    let (shown, showing) = channel();
                    if says.send((words.to_string(), shown)).is_ok() {
                        let _ = showing.recv();
                    }
                })
            })
        });
        // A turn that waits for a sign-in beats each time it looks for one.
        let mut waits_since = None::<Instant>;
        loop {
            match said.recv_timeout(look) {
                Ok((words, shown)) => {
                    show(&words);
                    cancel.beat();
                    let _ = shown.send(());
                }
                Err(RecvTimeoutError::Timeout) => {
                    // In this order: what ends just now says so before it goes.
                    let limit = if cancel.getting_ready() {
                        ready_limit
                    } else {
                        limit
                    };
                    let alive = cancel.alive_inside();
                    let still = cancel.still();
                    let working = matches!(alive, Alive::Command | Alive::Helper);
                    waits_since =
                        (cancel.waits()).then(|| waits_since.unwrap_or_else(Instant::now));
                    let idle = waits_since.map_or(still, |since| still.max(since.elapsed()));
                    let waited = patience.is_some_and(|most| !working && idle >= most);
                    if waited || alive == Alive::Nothing && still >= limit {
                        return Err(idle);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        match running.join() {
            Ok(Ok(ended)) => Ok(ended),
            // Its panic is still this turn's.
            Ok(Err(why)) => std::panic::resume_unwind(Box::new(why)),
            Err(why) => std::panic::resume_unwind(why),
        }
    }

    /// Walks away from the attempt that ran turn `key` in `session` and has died. Nothing it does
    /// if it comes back to life reaches the attempt that takes its place.
    pub(super) fn leave_behind(
        &self,
        key: &str,
        attempt: u32,
        session: &str,
        cancel: &CancelToken,
        still: Duration,
    ) {
        let barged_in = cancel.is_cancelled();
        let getting_ready = cancel.getting_ready();
        cancel.abandon();
        self.all_said(key);
        self.inner.runner.abandon(session);
        self.emit(
            "turn_stalled",
            Level::Warn,
            &[
                ("key", json!(key)),
                ("attempt", json!(attempt)),
                ("still_ms", json!(still.as_millis() as u64)),
                ("beats", json!(cancel.beats())),
                ("getting_ready", json!(getting_ready)),
                ("barged_in", json!(barged_in)),
            ],
        );
    }
}
