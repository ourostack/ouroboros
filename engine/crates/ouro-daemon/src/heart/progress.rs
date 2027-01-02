//! What the daemon shows of its own progress in `state/progress.json`, for a minder outside
//! (`ouro-v2 mind`) to read when it can't answer `/v1/health` in time. Processor time wouldn't do:
//! a busy loop burns it, and a daemon starved of it that waits its turn has almost none.

use crate::senses::peers::SETTLES;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How often the daemon writes it. The write is on a thread of its own and counts as no progress.
// 10 s: lane ouroboros-5106 for #5106 12-29, so a minder's minute has several, and an idle disk
// few; a guess, not measured.
pub(crate) const WRITE_EVERY: Duration = Duration::from_secs(10);

const FILE: &str = "state/progress.json";

/// Counted in memory as it happens.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    moves: AtomicU64,
    answered_ms: AtomicU64,
    ticked_ms: AtomicU64,
    settled_run: AtomicU64,
}

/// One writing of it. The times are the daemon's clock's, and 0 before the first.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    /// The daemon that wrote it, as in `daemon.json`.
    pub started_at_ms: u64,
    /// How often one of the scheduler's loops finished a round, or a request was answered.
    pub moves: u64,
    /// When it last had an answer to a request, even one whose asker had given up.
    pub answered_ms: u64,
    /// When its scheduler last went round, or got through a step of a round.
    pub ticked_ms: u64,
    /// When this was written.
    pub written_ms: u64,
    /// The start of the last run here that reached [`SETTLES`], this one or one before it, or 0. An
    /// older build doesn't write it.
    #[serde(default)]
    pub settled_run: u64,
}

impl Written {
    fn settled(&self) -> bool {
        let ran = self.written_ms.saturating_sub(self.started_at_ms);
        ran >= SETTLES.as_millis() as u64
    }
}

/// How long after a writing the next one comes, for a daemon up for `up_ms`: at the latest when it
/// has been up for [`SETTLES`], so that is on disk even if it is killed right after.
pub(crate) fn next_writing(up_ms: u64) -> Duration {
    match SETTLES.checked_sub(Duration::from_millis(up_ms)) {
        Some(left) if !left.is_zero() => left.min(WRITE_EVERY),
        _ => WRITE_EVERY,
    }
}

impl Progress {
    /// One of the scheduler's loops finished a round. One that is stuck in its work never does.
    pub(crate) fn moved(&self) {
        self.moves.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn answered(&self, now_ms: u64) {
        self.answered_ms.store(now_ms, Ordering::Release);
        self.moved();
    }

    /// The scheduler went round, or got through a step of a round. Only its own thread may say so,
    /// or another that still moves would hide that it is stuck.
    pub(crate) fn ticked(&self, now_ms: u64) {
        self.ticked_ms.store(now_ms, Ordering::Release);
    }

    /// How long ago the scheduler last went round, for `/v1/health`; `None` when none runs here.
    pub(crate) fn ticked_ms_ago(&self, now_ms: u64) -> Option<u64> {
        let at = self.ticked_ms.load(Ordering::Relaxed);
        (at > 0).then(|| now_ms.saturating_sub(at))
    }

    /// Keeps which run last settled here, which only the record of the run before this one says.
    /// Call it before the first writing, which replaces that record.
    pub(crate) fn carry_settled_run(&self, bundle: &Path) {
        let settled = settled_run(bundle).unwrap_or(0);
        self.settled_run.store(settled, Ordering::Relaxed);
    }

    /// Writes it whole or not at all, so a reader never finds half of it. `now_ms` is read last:
    /// an answer later than the writing would look like a clock set back, which stops the daemon.
    pub(crate) fn write(
        &self,
        bundle: &Path,
        started_at_ms: u64,
        now_ms: impl FnOnce() -> u64,
    ) -> std::io::Result<()> {
        let mut now = Written {
            started_at_ms,
            moves: self.moves.load(Ordering::Relaxed),
            answered_ms: self.answered_ms.load(Ordering::Acquire),
            ticked_ms: self.ticked_ms.load(Ordering::Acquire),
            settled_run: 0,
            written_ms: now_ms(),
        };
        // Kept from then on, so a clock set back later doesn't undo it.
        if now.settled() {
            self.settled_run.store(started_at_ms, Ordering::Relaxed);
        }
        now.settled_run = self.settled_run.load(Ordering::Relaxed);
        let (path, new) = (bundle.join(FILE), bundle.join("state/progress.json.new"));
        std::fs::write(&new, serde_json::to_vec(&now)?)?;
        std::fs::rename(new, path)
    }
}

/// What the daemon that started at `started_at_ms` last wrote; `None` when it can't be read or is
/// another daemon's.
pub fn read(bundle: &Path, started_at_ms: u64) -> Option<Written> {
    let text = std::fs::read(bundle.join(FILE)).ok()?;
    let written: Written = serde_json::from_slice(&text).ok()?;
    (written.started_at_ms == started_at_ms).then_some(written)
}

/// When the last daemon to run here for [`SETTLES`] had started, by this machine's clock: 0 when none
/// has since the record began, and `None` when it can't be read. An older build's record of a long
/// run counts that run too.
pub fn settled_run(bundle: &Path) -> Option<u64> {
    let text = std::fs::read(bundle.join(FILE)).ok()?;
    let last: Written = serde_json::from_slice(&text).ok()?;
    Some(if last.settled() {
        last.started_at_ms
    } else {
        last.settled_run
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_daemons_progress_is_read_back_and_never_taken_for_anothers() {
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        assert!(
            progress.write(dir.path(), 7, || 50).is_err(),
            "no state folder"
        );
        std::fs::create_dir(dir.path().join("state")).unwrap();
        assert_eq!(read(dir.path(), 7), None);
        assert_eq!(progress.ticked_ms_ago(50), None);
        progress.moved();
        progress.answered(30);
        progress.ticked(40);
        assert_eq!(progress.ticked_ms_ago(50), Some(10));
        // An answer and a step that come once the time is read wait for the next writing.
        let late = || {
            progress.answered(51);
            progress.ticked(52);
            50
        };
        progress.write(dir.path(), 7, late).unwrap();
        let written = Written {
            started_at_ms: 7,
            moves: 2,
            answered_ms: 30,
            ticked_ms: 40,
            written_ms: 50,
            settled_run: 0,
        };
        assert_eq!(read(dir.path(), 7), Some(written));
        assert_eq!(read(dir.path(), 8), None);
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert_eq!(read(dir.path(), 7), None);
    }

    /// Each run writes as the daemon does, from just after its start, and is killed on the minute, so
    /// it says nothing on its way out.
    #[test]
    fn the_last_run_to_settle_is_known_through_the_short_runs_after_it() {
        const MINUTE: u64 = 60_000;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let run = |started: u64, minutes: u64| {
            let progress = Progress::default();
            progress.carry_settled_run(dir.path());
            let mut at = 3;
            while at <= minutes * MINUTE {
                progress
                    .write(dir.path(), started, || started + at)
                    .unwrap();
                at += next_writing(at).as_millis() as u64;
            }
            // The clock is set back, and it writes once more.
            progress.write(dir.path(), started, || started).unwrap();
            settled_run(dir.path())
        };
        assert_eq!(settled_run(dir.path()), None);
        assert_eq!(run(MINUTE, 9), Some(0));
        assert_eq!(run(20 * MINUTE, 10), Some(20 * MINUTE));
        assert_eq!(run(41 * MINUTE, 2), Some(20 * MINUTE));
        assert_eq!(run(43 * MINUTE, 0), Some(20 * MINUTE));
        assert_eq!(run(50 * MINUTE, 21), Some(50 * MINUTE));

        // An older build's record of a long run counts it too, and one of a short run knows of none.
        let older = |written: u64| {
            let record = serde_json::json!({"started_at_ms": 80 * MINUTE, "moves": 1,
                "answered_ms": 1, "ticked_ms": 1, "written_ms": written * MINUTE});
            std::fs::write(dir.path().join(FILE), record.to_string()).unwrap();
            settled_run(dir.path())
        };
        assert_eq!(older(95), Some(80 * MINUTE));
        // The clock was set back during it.
        assert_eq!(older(70), Some(0));
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert_eq!(settled_run(dir.path()), None);
        assert_eq!(run(100 * MINUTE, 1), Some(0));
    }
}
