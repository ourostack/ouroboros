//! Only finished warnings go into a copy's note. The fleet doctor writes before posting a
//! turn, and the watch queues a task that may not run until after another copy has finished.

use super::{SAY_AGAIN, doctor_said, remember, remembered, say_again};
use crate::Daemon;
use crate::heart::copies::SILENT;
use ouro_arc::{ArcStore, HabitReceipt, ScheduledTask};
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

pub(crate) fn fleet_finished(store: &ArcStore, key: &str, now: u64) -> ouro_arc::Result<()> {
    store.set_flag(&format!("doctor-finished:{key}"), true, now)
}

pub(crate) fn completed_warnings(
    root: &Path,
    store: &ArcStore,
    receipts: &[HabitReceipt],
    tasks: &[ScheduledTask],
    since: u64,
) -> ouro_arc::Result<BTreeMap<String, u64>> {
    let mut warnings = BTreeMap::<String, u64>::new();
    let mut add = |id, at| {
        let latest = warnings.entry(id).or_default();
        *latest = (*latest).max(at);
    };
    let finished: HashSet<_> = receipts
        .iter()
        .filter(|r| {
            r.ran_at_ms >= since
                && r.habit_id.starts_with(WAKE_PREFIX)
                && r.kind == "scheduled_task"
                && r.outcome == "completed"
        })
        .map(|r| r.habit_id.as_str())
        .collect();
    for task in tasks {
        if let Some(at) = task.created_at_ms
            && finished.contains(task.id.as_str())
        {
            for id in task.peer_warnings.keys() {
                add(id.clone(), at);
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
        if turn.starts_with("doctor:") && store.flag(&format!("doctor-finished:{turn}"))? {
            add(warning_id(agent, problem), at);
        }
    }
    Ok(warnings)
}

/// A warning another copy handled isn't in the local fleet doctor's list of messages.
/// Remember which lines were red at the last complete read, including those we skipped.
#[derive(Default, Deserialize, Serialize)]
pub struct FleetReads(BTreeMap<String, FleetRead>);

#[derive(Deserialize, Serialize)]
struct FleetRead {
    at_ms: u64,
    red: BTreeMap<String, Option<u64>>,
}

impl FleetReads {
    const FILE: &str = "peer-doctor-reads";

    pub fn load(root: &Path) -> Self {
        remembered(root, Self::FILE)
    }

    pub fn last_clear(&self, agent: &str, id: &str) -> Option<u64> {
        let previous = self.0.get(&agent.to_lowercase())?;
        previous
            .red
            .get(id)
            .copied()
            .unwrap_or(Some(previous.at_ms))
    }

    pub fn observe(&mut self, agent: &str, at_ms: u64, ids: impl Iterator<Item = String>) {
        let agent = agent.to_lowercase();
        if self.0.get(&agent).is_some_and(|last| last.at_ms > at_ms) {
            return;
        }
        let red = ids
            .map(|id| {
                let after = self.last_clear(&agent, &id);
                (id, after)
            })
            .collect();
        self.0.insert(agent, FleetRead { at_ms, red });
    }

    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        remember(root, Self::FILE, self)
    }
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
pub(crate) fn already_heard(
    daemon: &Daemon,
    store: &ArcStore,
    task: &ScheduledTask,
) -> ouro_arc::Result<bool> {
    if task.peer_warnings.is_empty() {
        return Ok(false);
    }
    let root = daemon.bundle().root();
    let now = daemon.clock().now_ms();
    let heard = heard_warnings(root, now);
    let local = completed_warnings(
        root,
        store,
        &store.list_habit_receipts(None)?,
        &store.list_scheduled_tasks()?,
        now.saturating_sub(SAY_AGAIN.as_millis() as u64),
    )?;
    Ok(task.peer_warnings.iter().all(|(id, &after)| {
        heard
            .get(id)
            .max(local.get(id))
            .is_some_and(|&at| Some(at) > after && at <= now && !say_again(at, now))
    }))
}
