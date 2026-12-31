//! Content-free measurements of the work before an engine turn starts.

use crate::Daemon;
use ouro_core::CancelToken;
pub(crate) use ouro_core::telemetry::PreparationPhase as Phase;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) struct Preparation<'a> {
    daemon: &'a Daemon,
    /// The turn these rows and its `turn_start` share.
    turn_id: i64,
    began: Instant,
    phase: Phase,
    since: Instant,
    elapsed: BTreeMap<&'static str, u64>,
    finished: bool,
    discarded: bool,
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

impl<'a> Preparation<'a> {
    pub(crate) fn new(daemon: &'a Daemon) -> Self {
        Self::taken_up(daemon, None, Duration::ZERO)
    }

    /// [`Self::new`] for a turn its host may have taken up before the engine had it.
    pub(crate) fn hosted(daemon: &'a Daemon, cancel: &CancelToken) -> Self {
        let told_friends = cancel.told_friends().unwrap_or_default();
        Self::taken_up(daemon, cancel.taken_at(), told_friends)
    }

    fn taken_up(daemon: &'a Daemon, taken: Option<Instant>, told_friends: Duration) -> Self {
        let now = Instant::now();
        let began = taken.unwrap_or(now);
        let mut elapsed = BTreeMap::new();
        if taken.is_some() {
            let host = now.duration_since(began).saturating_sub(told_friends);
            elapsed.insert(Phase::Host.name(), millis(host));
            elapsed.insert(Phase::Friends.name(), millis(told_friends));
        }
        Self {
            daemon,
            turn_id: ouro_core::turn::new_turn_id(),
            began,
            phase: Phase::Refresh,
            since: now,
            elapsed,
            finished: false,
            discarded: false,
        }
    }

    pub(crate) fn turn_id(&self) -> i64 {
        self.turn_id
    }

    pub(crate) fn next(&mut self, phase: Phase) {
        let elapsed = millis(self.since.elapsed());
        let total = self.elapsed.entry(self.phase.name()).or_default();
        *total = total.saturating_add(elapsed);
        self.phase = phase;
        self.since = Instant::now();
    }

    pub(crate) fn finish(mut self) {
        self.finished = true;
    }

    pub(crate) fn discard(mut self) {
        self.discarded = true;
    }
}

impl Drop for Preparation<'_> {
    fn drop(&mut self) {
        if self.discarded {
            return;
        }
        self.next(self.phase);
        self.daemon.sink.emit(
            TelemetryEvent::new(
                "daemon",
                "turn_preparation",
                Level::Info,
                self.daemon.clock.now_ms(),
            )
            .attr("turn_id", self.turn_id)
            .attr("finished", self.finished)
            .attr("elapsed_ms", millis(self.began.elapsed()))
            .attr("phases_ms", serde_json::json!(self.elapsed)),
        );
    }
}
