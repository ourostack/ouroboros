#[path = "../../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

pub use contract::live;
use serde_json::Value;

// One-minute waits for a rate limit in a whole run; a round still limited after them is listed as
// not counted. 10: ax-and-harness-show 12-27, leaves most of the job's 40 min; guess, not measured
pub const MAX_WAITS: u32 = 10;

pub fn live_targets(file: &str) -> Result<(Vec<live::Target>, usize), String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    std::fs::remove_file(file).map_err(|e| format!("{file}: {e}"))?;
    let secrets: Value =
        serde_json::from_str(&raw).map_err(|_| "the secrets file is not JSON".to_string())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() {
        return Err("the secrets file names no provider the engine can use".into());
    }
    // `live::targets` also notes every provider nobody configured. Only count requested entries.
    let configured = secrets["providerContract"].as_array().map_or(1, Vec::len);
    let skipped = configured - targets.len();
    Ok((targets, skipped))
}
