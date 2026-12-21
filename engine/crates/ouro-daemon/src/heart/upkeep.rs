//! Keeps what the bundle leaves behind in `state/` bounded, with no archive: a shell call's
//! full-output log (`state/overflow/`) is deleted once it is a week old, and a log file in
//! `state/daemon/logs/` that passes 5 MB is cut to its newest 1 MB.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// How long a shell call's full output stays readable after the call.
pub const OVERFLOW_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A log file is cut once it passes this size...
pub const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// ...to about its newest this many bytes, starting at a whole line.
pub const LOG_KEEP_BYTES: u64 = 1024 * 1024;

/// What one sweep removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub overflow_removed: usize,
    pub logs_cut: usize,
    pub bytes_freed: u64,
}

/// Sweeps `bundle_root`'s `state/` as of `now`. Anything it cannot read or change is left as it
/// was, for the next sweep.
pub fn sweep(bundle_root: &Path, now: SystemTime) -> Swept {
    let state = bundle_root.join("state");
    let mut swept = Swept::default();
    for entry in fs::read_dir(state.join("overflow"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > OVERFLOW_MAX_AGE);
        let named = path.extension().is_some_and(|e| e == "log");
        if meta.is_file() && named && old && fs::remove_file(&path).is_ok() {
            swept.overflow_removed += 1;
            swept.bytes_freed += meta.len();
        }
    }
    for entry in fs::read_dir(state.join("daemon").join("logs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file()
            && meta.len() > LOG_MAX_BYTES
            && let Some(kept) = cut_to_tail(&path, meta.len())
        {
            swept.logs_cut += 1;
            swept.bytes_freed += meta.len() - kept;
        }
    }
    swept
}

/// Cuts `path` to its newest whole lines within [`LOG_KEEP_BYTES`] and returns the size kept.
/// The file is truncated in place, never replaced, so a process still appending to it (a
/// launchd job's stderr is opened for append) carries on at the new end.
fn cut_to_tail(path: &Path, len: u64) -> Option<u64> {
    let mut file = OpenOptions::new().read(true).write(true).open(path).ok()?;
    file.seek(SeekFrom::Start(len - LOG_KEEP_BYTES)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    let tail = &tail[start..];
    file.set_len(0).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    file.write_all(tail).ok()?;
    Some(tail.len() as u64)
}
