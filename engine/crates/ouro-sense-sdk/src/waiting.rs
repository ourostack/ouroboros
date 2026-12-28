//! How a sense that isn't ready to connect yet, such as one whose key is in a locked vault, says
//! it is waiting on purpose, so the daemon doesn't take it for a hung one and restart it.

use std::path::{Path, PathBuf};
use std::time::Duration;

// 3 min: Copilot 2026-12-28, a wait of a minute between looks plus a slow vault; guess.
const FRESH: Duration = Duration::from_secs(180);

fn mark(bundle: &Path, sense_id: &str) -> PathBuf {
    bundle.join("state/sense-waiting").join(sense_id)
}

/// Says `sense_id` is waiting now. It holds for three minutes, so say it again at each look.
pub fn waiting(bundle: &Path, sense_id: &str) -> std::io::Result<()> {
    let mark = mark(bundle, sense_id);
    if let Some(dir) = mark.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(mark, crate::now_ms().to_string())
}

/// Whether `sense_id` said lately that it is waiting.
pub fn is_waiting(bundle: &Path, sense_id: &str) -> bool {
    let said = std::fs::read_to_string(mark(bundle, sense_id));
    let said = said.ok().and_then(|at| at.trim().parse::<u64>().ok());
    said.and_then(|at| crate::now_ms().checked_sub(at))
        .is_some_and(|ago| u128::from(ago) < FRESH.as_millis())
}
