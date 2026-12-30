//! Content-free measurements of the work before an engine turn starts.

use crate::Daemon;
pub(crate) use ouro_core::telemetry::PreparationPhase as Phase;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub(crate) struct Preparation<'a> {
    daemon: &'a Daemon,
    id: u64,
    side: bool,
    began: Instant,
    phase: Phase,
    since: Instant,
    elapsed: BTreeMap<&'static str, u64>,
    finished: bool,
    discarded: bool,
}

impl<'a> Preparation<'a> {
    pub(crate) fn new(daemon: &'a Daemon, side: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let now = Instant::now();
        Self {
            daemon,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            side,
            began: now,
            phase: Phase::Refresh,
            since: now,
            elapsed: BTreeMap::new(),
            finished: false,
            discarded: false,
        }
    }

    pub(crate) fn next(&mut self, phase: Phase) {
        let elapsed = u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX);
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
            .attr("preparation_id", self.id)
            .attr("side", self.side)
            .attr("finished", self.finished)
            .attr(
                "elapsed_ms",
                u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX),
            )
            .attr("phases_ms", serde_json::json!(self.elapsed)),
        );
    }
}
