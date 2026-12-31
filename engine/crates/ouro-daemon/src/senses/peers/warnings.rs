//! Only finished warnings go into a copy's note. The fleet doctor writes before posting a
//! turn, and the watch queues a task that may not run until after another copy has finished.

use super::{
    Doctor, SAY_AGAIN, doctor_said, last_read, red_prompt, remember, remembered, say_again,
    still_unread,
};
use crate::Daemon;
use crate::heart::copies::SILENT;
use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) const WAKE_PREFIX: &str = "peer-doctor-";
const COMPLETED: &str = "peer_doctor_warnings";

/// Both readers know the agent's name, even when the local peers file gives it an alias.
/// Leave the doctor's words out of the notes and their local copy.
pub fn warning_id(agent: &str, problem: &str) -> String {
    let key = format!("{}\0{problem}", agent.to_lowercase());
    format!("{:x}", Sha256::digest(key))
}

/// Write only what this machine successfully handled. Neither a received note nor a
/// scheduler replay of an already closed turn is a new delivery.
fn finished(store: &ArcStore, lines: impl Iterator<Item = (String, u64)>) -> ouro_arc::Result<()> {
    store.transaction(|tx| {
        for (id, at) in lines {
            match tx.get_record(COMPLETED, &id)? {
                Some(old) if old.body.as_u64() >= Some(at) => {}
                Some(old) => {
                    tx.cas_update(COMPLETED, &id, old.generation, &Value::from(at))?;
                }
                None => {
                    tx.put_record(COMPLETED, &id, &Value::from(at))?;
                }
            }
        }
        Ok(())
    })
}

pub(crate) fn wake_finished(store: &ArcStore, task: &ScheduledTask) -> ouro_arc::Result<()> {
    if let (Some(wake), Some(at)) = (&task.peer_warnings, task.created_at_ms) {
        finished(store, wake.lines.iter().map(|line| (line.id.clone(), at)))?;
    }
    Ok(())
}

/// A task can settle without running, or run with just some of its original lines.
/// Keep the queue time only while the task is live. After that, use actual local delivery.
pub(super) fn settle_pending(store: &ArcStore, seen: &mut Doctor) -> ouro_arc::Result<()> {
    for notice in seen.notices.values_mut() {
        let Some(task) = &notice.pending else {
            continue;
        };
        if store
            .get_scheduled_task(task)?
            .is_some_and(|task| task.body.enabled)
        {
            continue;
        }
        notice.pending = None;
        notice.local_ms = store
            .get_record(COMPLETED, &notice.id)?
            .and_then(|record| record.body.as_u64())
            .filter(|&at| Some(at) > notice.after_ms);
    }
    Ok(())
}

pub(crate) fn fleet_finished(root: &Path, store: &ArcStore, key: &str) -> ouro_arc::Result<()> {
    let path = doctor_said(root);
    let fleet: BTreeMap<String, Value> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(ouro_arc::ArcError::Io { path, source }),
    };
    let matching = fleet.iter().filter_map(|(line, entry)| {
        let (agent, problem) = line.split_once(' ')?;
        let at = entry["at_ms"].as_u64()?;
        (entry["peer_turn"].as_str()? == key).then(|| (warning_id(agent, problem), at))
    });
    finished(store, matching)
}

pub(crate) fn completed_warnings(
    store: &ArcStore,
    since: u64,
) -> ouro_arc::Result<BTreeMap<String, u64>> {
    let mut warnings = BTreeMap::new();
    for record in store.list(COMPLETED)? {
        let at: u64 = serde_json::from_value(record.body)?;
        if at >= since {
            warnings.insert(record.id, at);
        }
    }
    Ok(warnings)
}

/// A warning another copy handled isn't in the local fleet doctor's list of messages.
/// Remember which lines were red at the last read, including those we skipped or couldn't read.
#[derive(Default, Deserialize, Serialize)]
pub struct FleetReads(BTreeMap<String, FleetRead>);

#[derive(Deserialize, Serialize)]
struct FleetRead {
    at_ms: u64,
    red: BTreeMap<String, Option<u64>>,
    #[serde(default)]
    unread: BTreeMap<String, Option<u64>>,
}

impl FleetRead {
    fn last_read(&self, what: &str) -> Option<u64> {
        last_read(&self.unread, what, Some(self.at_ms))
    }
}

impl FleetReads {
    const FILE: &str = "peer-doctor-reads";

    pub fn load(root: &Path) -> Self {
        remembered(root, Self::FILE)
    }

    pub fn last_clear(&self, agent: &str, id: &str) -> Option<u64> {
        let previous = self.0.get(&agent.to_lowercase())?;
        let problem = id.split_once(' ')?.1;
        previous
            .red
            .get(id)
            .copied()
            .unwrap_or_else(|| previous.last_read(problem))
    }

    /// Whether another copy lately named a plugin behind the check `id`, which this read can't
    /// name. What it said isn't among this copy's own notices.
    pub fn named_elsewhere(
        &self,
        agent: &str,
        id: &str,
        heard: &BTreeMap<String, u64>,
        now: u64,
    ) -> bool {
        let prefix = format!("{id}:");
        self.0.get(&agent.to_lowercase()).is_some_and(|read| {
            read.red.iter().any(|(key, &after)| {
                key.starts_with(&prefix)
                    && key
                        .split_once(' ')
                        .and_then(|(_, problem)| heard.get(&warning_id(agent, problem)))
                        .is_some_and(|&at| Some(at) > after && !say_again(at, now))
            })
        })
    }

    pub fn observe(
        &mut self,
        agent: &str,
        at_ms: u64,
        ids: impl Iterator<Item = String>,
        missing: impl Iterator<Item = String>,
        unread: impl Fn(&str) -> bool,
    ) {
        let agent = agent.to_lowercase();
        if self.0.get(&agent).is_some_and(|last| last.at_ms > at_ms) {
            return;
        }
        let mut red: BTreeMap<_, _> = ids
            .map(|id| {
                let after = self.last_clear(&agent, &id);
                (id, after)
            })
            .collect();
        if let Some(old) = self.0.get(&agent) {
            for (key, &after) in &old.red {
                if unread(key) {
                    red.insert(key.clone(), after);
                }
            }
        }
        let previous = self.0.get(&agent);
        let none = BTreeMap::new();
        let before = previous.map_or(&none, |read| &read.unread);
        let unread = still_unread(before, missing, previous.map(|read| read.at_ms));
        self.0.insert(agent, FleetRead { at_ms, red, unread });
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

pub fn include_local(
    warnings: &mut BTreeMap<String, u64>,
    store: &ArcStore,
    now: u64,
) -> ouro_arc::Result<()> {
    let since = now.saturating_sub(SAY_AGAIN.as_millis() as u64);
    for (id, at) in completed_warnings(store, since)? {
        if at <= now {
            let latest = warnings.entry(id).or_default();
            *latest = (*latest).max(at);
        }
    }
    Ok(())
}

pub(super) fn known_warnings(daemon: &Daemon) -> BTreeMap<String, u64> {
    let now = daemon.clock().now_ms();
    let mut heard = heard_warnings(daemon.bundle().root(), now);
    let local = daemon
        .arc_store()
        .and_then(|store| include_local(&mut heard, &store, now).map_err(Into::into));
    if let Err(error) = local {
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("senses", "peer_warnings_unread", Level::Warn, now)
                .attr("error", error.to_string()),
        );
    }
    heard
}

/// A fleet turn can finish between the watch's read and the scheduler's next tick.
/// Drop only the lines already covered, including from what this turn will report as done.
pub(crate) fn already_heard(daemon: &Daemon, task: &mut ScheduledTask) -> bool {
    let Some(wake) = &mut task.peer_warnings else {
        return false;
    };
    let heard = known_warnings(daemon);
    let now = daemon.clock().now_ms();
    let before = wake.lines.len();
    wake.lines.retain(|line| {
        heard
            .get(&line.id)
            .is_none_or(|&at| Some(at) <= line.after_ms || say_again(at, now))
    });
    if wake.lines.is_empty() {
        return true;
    }
    if wake.lines.len() != before {
        task.prompt = red_prompt(wake);
    }
    false
}
