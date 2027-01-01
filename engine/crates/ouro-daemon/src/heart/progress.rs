//! What the daemon shows of its own progress in `state/progress.json`, for a minder outside
//! (`ouro-v2 mind`) to read when it can't answer `/v1/health` in time. Processor time wouldn't do:
//! a busy loop burns it, and a daemon starved of it that waits its turn has almost none.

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

    /// Writes it whole or not at all, so a reader never finds half of it. `now_ms` is read last:
    /// an answer later than the writing would look like a clock set back, which stops the daemon.
    pub(crate) fn write(
        &self,
        bundle: &Path,
        started_at_ms: u64,
        now_ms: impl FnOnce() -> u64,
    ) -> std::io::Result<()> {
        let now = Written {
            started_at_ms,
            moves: self.moves.load(Ordering::Relaxed),
            answered_ms: self.answered_ms.load(Ordering::Acquire),
            ticked_ms: self.ticked_ms.load(Ordering::Acquire),
            written_ms: now_ms(),
        };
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
        };
        assert_eq!(read(dir.path(), 7), Some(written));
        assert_eq!(read(dir.path(), 8), None);
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert_eq!(read(dir.path(), 7), None);
    }
}
