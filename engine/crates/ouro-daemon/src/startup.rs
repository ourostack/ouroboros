//! Content-free measurements of the work before an engine turn starts.

use crate::Daemon;
use ouro_core::CancelToken;
pub(crate) use ouro_core::telemetry::PreparationPhase as Phase;
use ouro_core::telemetry::{
    BeforeReady, EvidenceParts, Level, NotesRead, TelemetryEvent, TelemetrySink,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) struct Preparation<'a> {
    daemon: &'a Daemon,
    began: Instant,
    phase: Phase,
    since: Instant,
    elapsed: BTreeMap<&'static str, u64>,
    notes_read: NotesRead,
    evidence_parts: EvidenceParts,
    before_ready: BeforeReady,
    finished: bool,
    discarded: bool,
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// Does `work`, and adds how long it took to `spent_ms`.
pub(crate) fn timed<T>(spent_ms: &mut u64, work: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let done = work();
    *spent_ms = spent_ms.saturating_add(millis(began.elapsed()));
    done
}

impl<'a> Preparation<'a> {
    pub(crate) fn new(daemon: &'a Daemon) -> Self {
        Self::taken_up(daemon, None, Duration::ZERO)
    }

    /// [`Self::new`] for a turn its host may have taken up before the engine had it.
    pub(crate) fn hosted(daemon: &'a Daemon, cancel: &CancelToken) -> Self {
        let told_friends = cancel.told_friends().unwrap_or_default();
        let mut hosted = Self::taken_up(daemon, cancel.taken_at(), told_friends);
        hosted.before_ready = cancel.before_ready().unwrap_or_default();
        hosted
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
            began,
            phase: Phase::Refresh,
            since: now,
            elapsed,
            notes_read: NotesRead::default(),
            evidence_parts: EvidenceParts::default(),
            before_ready: BeforeReady::default(),
            finished: false,
            discarded: false,
        }
    }

    pub(crate) fn next(&mut self, phase: Phase) {
        let elapsed = millis(self.since.elapsed());
        let total = self.elapsed.entry(self.phase.name()).or_default();
        *total = total.saturating_add(elapsed);
        self.phase = phase;
        self.since = Instant::now();
    }

    /// For the read of the other copies' notes to say where its time went.
    pub(crate) fn notes_read(&mut self) -> &mut NotesRead {
        &mut self.notes_read
    }

    /// For what the turn is told of who wrote to say where its time went.
    pub(crate) fn evidence_parts(&mut self) -> &mut EvidenceParts {
        &mut self.evidence_parts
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
        let mut event = TelemetryEvent::new(
            "daemon",
            "turn_preparation",
            Level::Info,
            self.daemon.clock.now_ms(),
        )
        .attr("finished", self.finished)
        .attr("elapsed_ms", millis(self.began.elapsed()))
        .attr("phases_ms", serde_json::json!(self.elapsed));
        if self.notes_read != NotesRead::default() {
            event = event.attr("notes_read", serde_json::json!(self.notes_read));
        }
        if self.evidence_parts != EvidenceParts::default() {
            event = event.attr("evidence_parts", serde_json::json!(self.evidence_parts));
        }
        if self.before_ready != BeforeReady::default() {
            event = event.attr("before_ready", serde_json::json!(self.before_ready));
        }
        self.daemon.sink.emit(event.in_turn());
    }
}
