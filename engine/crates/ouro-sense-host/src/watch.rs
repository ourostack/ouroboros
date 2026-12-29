//! Runs a chat's turn on a thread of its own, so one that has died can be left behind.
//!
//! A turn has died when nothing in it is alive (see [`Alive`]) and it has stood still for
//! [`crate::config::HostConfig::stall_ms`]. A thread can't be stopped from outside, so the host
//! walks away from it and the turn goes on from its last saved step in a new attempt.

use super::Host;
use crate::runner::TurnRunner;
use ouro_core::exec::{Alive, CancelToken};
use ouro_core::telemetry::Level;
use serde_json::json;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

impl Host {
    /// Runs `turn`, showing with `show` each piece it writes before it writes the next. An error
    /// is a turn that died: how long it had stood still.
    pub(super) fn watched<T: Send + 'static>(
        &self,
        cancel: &CancelToken,
        turn: impl FnOnce(&dyn TurnRunner, &mut dyn FnMut(&str)) -> T + Send + 'static,
        mut show: impl FnMut(&str),
    ) -> Result<T, Duration> {
        let limit = Duration::from_millis(self.inner.config.stall_ms.max(1));
        // 1 s: this lane 12-27, ouroboros#3801, small beside the 3 minutes it measures; a guess.
        let look = (limit / 4).min(Duration::from_millis(50));
        let mut peak = Duration::ZERO;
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
        loop {
            match said.recv_timeout(look) {
                Ok((words, shown)) => {
                    show(&words);
                    cancel.beat();
                    let _ = shown.send(());
                }
                Err(RecvTimeoutError::Timeout) => {
                    // In this order: what ends just now says so before it goes.
                    let dead = cancel.alive_inside() == Alive::Nothing;
                    let still = cancel.still();
                    if !dead || still < peak {
                        note(limit, peak, "alive");
                        peak = Duration::ZERO;
                    }
                    if dead {
                        peak = still;
                    }
                    if dead && still >= limit {
                        note(limit, still, "died");
                        return Err(still);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    note(limit, peak, "alive");
                    break;
                }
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
                ("barged_in", json!(barged_in)),
            ],
        );
    }
}

fn note(limit: Duration, still: Duration, what: &str) {
    use std::io::Write;
    if still.as_millis() < 250 {
        return;
    }
    let Ok(path) = std::env::var("QUIET_LOG") else {
        return;
    };
    let line = format!(
        "{what} limit={} still={}\n",
        limit.as_millis(),
        still.as_millis()
    );
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    let _ = file.unwrap().write_all(line.as_bytes());
}
