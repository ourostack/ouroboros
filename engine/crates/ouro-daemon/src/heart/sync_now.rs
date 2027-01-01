//! Which step a bundle sync is at while it runs, kept where another process can read it: what
//! happened in a sync is only recorded once it ends.

use std::io;
use std::path::{Path, PathBuf};

use ouro_arc::format_iso8601_utc;
use ouro_core::{Clock, SystemClock};
#[cfg(windows)]
use ouro_sandbox::inspect_job_process as inspect_process;
#[cfg(not(windows))]
use ouro_sandbox::inspect_process;
use serde_json::{Value, json};

fn path(root: &Path) -> PathBuf {
    root.join("state/bundle-sync-now.json")
}

/// A sync this process is running. Its record goes when this is dropped; one that a killed process
/// left behind no longer counts.
pub struct SyncNow {
    root: PathBuf,
    start_token: u64,
    since_ms: u64,
}

impl SyncNow {
    pub fn begin(root: &Path) -> io::Result<Self> {
        let me = inspect_process(std::process::id())?
            .ok_or_else(|| io::Error::other("cannot identify this process"))?;
        let now = Self {
            root: root.to_path_buf(),
            start_token: me.start_token,
            since_ms: SystemClock.now_ms(),
        };
        now.at("getting ready")?;
        Ok(now)
    }

    /// Notes what the sync does from now on, in words that follow "it has been". Guests can read
    /// them, so they name no file, address or person.
    pub fn at(&self, step: &'static str) -> io::Result<()> {
        let record = json!({
            "pid": std::process::id(), "start_token": self.start_token,
            "since_ms": self.since_ms, "step": step, "step_since_ms": SystemClock.now_ms(),
        });
        let pending = path(&self.root).with_extension("json.new");
        std::fs::write(&pending, record.to_string())?;
        std::fs::rename(&pending, path(&self.root))
    }
}

impl Drop for SyncNow {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(path(&self.root));
    }
}

/// Since when the bundle's sync has been running and at which step, when one is running now.
pub fn says(root: &Path) -> Option<String> {
    let record: Value = serde_json::from_slice(&std::fs::read(path(root)).ok()?).ok()?;
    let pid = u32::try_from(record["pid"].as_u64()?).ok()?;
    let running = inspect_process(pid).ok()??;
    if running.zombie || record["start_token"].as_u64() != Some(running.start_token) {
        return None;
    }
    Some(format!(
        "a sync has been running since {}, and since {} it has been {}",
        format_iso8601_utc(record["since_ms"].as_u64()?),
        format_iso8601_utc(record["step_since_ms"].as_u64()?),
        record["step"].as_str()?,
    ))
}
