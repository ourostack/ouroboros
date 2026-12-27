//! Only finished warnings go into a copy's note. The fleet doctor writes before posting a
//! turn, and the watch queues a task that may not run until after another copy has finished.

use super::{A2A, Seen, doctor_said, remember, remembered, say_again};
use crate::heart::copies::SILENT;
use ouro_arc::{ArcStore, HabitReceipt, TurnStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

pub(crate) const WAKE_PREFIX: &str = "peer-doctor-";

/// Both readers know the agent's name, even when the local peers file gives it an alias.
/// Leave the doctor's words out of the notes and their local copy.
pub fn warning_id(agent: &str, problem: &str) -> String {
    let key = format!("{}\0{problem}", agent.to_lowercase());
    format!("{:x}", Sha256::digest(key))
}

pub(crate) fn completed_warnings(
    root: &Path,
    store: &ArcStore,
    receipts: &[HabitReceipt],
) -> ouro_arc::Result<BTreeMap<String, u64>> {
    let mut warnings = BTreeMap::<String, u64>::new();
    let mut add = |id, at| {
        let latest = warnings.entry(id).or_default();
        *latest = (*latest).max(at);
    };
    let finished: HashSet<_> = receipts
        .iter()
        .filter(|r| {
            r.habit_id.starts_with(WAKE_PREFIX)
                && r.kind == "scheduled_task"
                && r.outcome == "completed"
        })
        .map(|r| r.habit_id.as_str())
        .collect();
    let known: BTreeMap<String, Seen> = remembered(root, A2A);
    for seen in known.into_values() {
        for notice in seen.doctor.notices.into_values() {
            if notice
                .wake
                .as_deref()
                .is_some_and(|id| finished.contains(id))
            {
                add(notice.id, notice.at_ms);
            }
        }
    }
    let path = doctor_said(root);
    let fleet: BTreeMap<String, Value> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(source) => return Err(ouro_arc::ArcError::Io { path, source }),
    };
    for (key, entry) in fleet {
        let (Some((agent, problem)), Some(turn), Some(at)) = (
            key.split_once(' '),
            entry["peer_turn"].as_str(),
            entry["at_ms"].as_u64(),
        ) else {
            continue;
        };
        if turn.starts_with("doctor:")
            && store.turn_attempt(turn)?.is_some_and(|t| {
                t.status == TurnStatus::Completed && t.attempts > 0 && t.last_error.is_none()
            })
            && !store.turn_refused(turn)?
        {
            add(warning_id(agent, problem), at);
        }
    }
    Ok(warnings)
}

/// The CLI runs outside the daemon. Give both readers the same short-lived view of the
/// last fetch, never this copy's own evidence or the last good fetch after a failed one.
const HEARD: &str = "peer-doctor-heard";

#[derive(Default, Deserialize, Serialize)]
struct Heard {
    read_ms: u64,
    warnings: BTreeMap<String, u64>,
}

pub(crate) fn remember_warnings(
    root: &Path,
    read_ms: u64,
    warnings: BTreeMap<String, u64>,
) -> std::io::Result<()> {
    if warnings.is_empty() && remembered::<Heard>(root, HEARD).warnings.is_empty() {
        return Ok(());
    }
    remember(root, HEARD, &Heard { read_ms, warnings })
}

pub fn heard_warnings(root: &Path, now: u64) -> BTreeMap<String, u64> {
    let mut heard: Heard = remembered(root, HEARD);
    if now
        .checked_sub(heard.read_ms)
        .is_some_and(|age| age < SILENT)
    {
        heard.warnings.retain(|_, at| *at <= heard.read_ms);
        heard.warnings
    } else {
        BTreeMap::new()
    }
}

/// A fleet turn can finish between the watch's read and the scheduler's next tick.
/// Keep the wake if even one line in it still needs attention.
pub(crate) fn already_heard(root: &Path, task: &str, now: u64) -> bool {
    if !task.starts_with(WAKE_PREFIX) {
        return false;
    }
    let heard = heard_warnings(root, now);
    let known: BTreeMap<String, Seen> = remembered(root, A2A);
    let mut found = false;
    for notice in known.values().flat_map(|s| s.doctor.notices.values()) {
        if notice.wake.as_deref() == Some(task) {
            found = true;
            if !heard
                .get(&notice.id)
                .is_some_and(|&at| Some(at) > notice.after_ms && !say_again(at, now))
            {
                return false;
            }
        }
    }
    found
}
