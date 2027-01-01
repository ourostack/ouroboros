//! Work that only its original machine can resume. A declaration and the work it ends
//! commit together; a copied PID is never a reason to signal a local process.

use crate::machine::{UNKNOWN_MACHINE, came_from_elsewhere, remembered};
use crate::store::Tx;
use crate::{ArcStore, JobMonitor, KIND_JOB_MONITORS, Result, ScheduledTask};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;

pub const LEFT_ELSEWHERE: &str = "another machine was running this turn when the database was copied here, and finishes it there";
const LOSSES: &str = "machine_losses";

#[derive(Default)]
pub struct MachineWork {
    pub watches: Vec<WatchWork>,
    /// Inbound keys of cut-off turns with neither a sense nor a scheduler.
    pub turns: Vec<String>,
}

pub struct WatchWork {
    pub task: ScheduledTask,
    pub monitor: JobMonitor,
    pub turns: Vec<String>,
}

fn losses(tx: &Tx<'_>) -> Result<BTreeMap<String, u64>> {
    let body: Option<String> = tx
        .conn()
        .query_row(
            "SELECT body FROM runtime_blobs WHERE key = ?1",
            [LOSSES],
            |r| r.get(0),
        )
        .optional()?;
    Ok(body
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

fn work(
    tx: &Tx<'_>,
    before: Option<&BTreeMap<String, u64>>,
) -> Result<BTreeMap<String, MachineWork>> {
    let mut groups = BTreeMap::<String, MachineWork>::new();
    let here = match remembered(tx)? {
        Some(id) => id,
        None if came_from_elsewhere(tx)? => UNKNOWN_MACHINE.to_string(),
        None => return Ok(groups),
    };
    let covered = |machine: &str, at: u64| {
        before.is_none_or(|limits| limits.get(machine).is_some_and(|limit| at < *limit))
    };
    let mut watches = tx.conn().prepare(
        "SELECT t.body, m.body, j.machine_id FROM scheduled_tasks t \
         JOIN arc_records m ON m.kind = ?1 AND m.id = t.id \
         LEFT JOIN jobs j ON j.job_id = json_extract(m.body, '$.job_id') \
         WHERE json_extract(t.body, '$.status') <> 'cancelled' AND \
         (NOT coalesce(json_extract(m.body, '$.done'), 0) OR \
          json_extract(t.body, '$.status') IN ('watching', 'paused', 'running', 'active', 'interrupted'))",
    )?;
    let mut rows = watches.query([KIND_JOB_MONITORS])?;
    while let Some(row) = rows.next()? {
        let task: ScheduledTask = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let job_machine: Option<String> = row.get(2)?;
        let machine = task
            .machine_id
            .as_ref()
            .or(job_machine.as_ref())
            .unwrap_or(&here);
        if covered(machine, task.created_at_ms.unwrap_or_default()) {
            groups
                .entry(machine.clone())
                .or_default()
                .watches
                .push(WatchWork {
                    task,
                    monitor: serde_json::from_str(&row.get::<_, String>(1)?)?,
                    turns: Vec::new(),
                });
        }
    }
    // A message stays with its sense, including the decision whether a reply may
    // have gone out. An ordinary habit/task occurrence stays with the scheduler.
    let mut turns = tx.conn().prepare(
        "SELECT t.inbound_key, t.machine_id, i.received_at_ms \
         FROM turn_attempts t JOIN inbound_journal i ON t.inbound_key = i.idempotency_key \
         WHERE ((t.status IN ('pending','running') AND t.last_error IS NULL) \
            OR (t.status = 'abandoned' AND t.last_error = ?1)) \
         AND json_extract(i.payload, '$.sense_id') IS NULL ORDER BY i.seq",
    )?;
    let mut rows = turns.query([LEFT_ELSEWHERE])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let machine = row
            .get::<_, Option<String>>(1)?
            .unwrap_or_else(|| here.clone());
        // The watch is the unit of work. It can have fired again while cut off,
        // even after its owner was declared lost. Never resume that wake alone.
        if let Some((session, _)) = key
            .strip_prefix("scheduled:")
            .and_then(|k| k.rsplit_once(':'))
        {
            if let Some(watch) = groups
                .get_mut(&machine)
                .and_then(|g| g.watches.iter_mut().find(|w| w.task.id == session))
            {
                watch.turns.push(key);
            }
        } else if !key.starts_with("habit:") && covered(&machine, row.get(2)?) {
            groups.entry(machine).or_default().turns.push(key);
        }
    }
    Ok(groups)
}

impl ArcStore {
    pub fn machine_work(&self) -> Result<BTreeMap<String, MachineWork>> {
        self.read_transaction(|tx| work(tx, None))
    }

    pub fn machine_losses(&self) -> Result<BTreeMap<String, u64>> {
        self.read_transaction(losses)
    }

    /// Merge new declarations monotonically, whether made here or read from a copy.
    pub fn apply_machine_losses(
        &self,
        mut incoming: BTreeMap<String, u64>,
        observed_at_ms: u64,
    ) -> Result<BTreeMap<String, MachineWork>> {
        self.transaction(|tx| {
            let mut known = losses(tx)?;
            incoming.retain(|id, at| known.get(id).is_none_or(|old| *at > *old));
            if incoming.is_empty() {
                return Ok(BTreeMap::new());
            }
            let here = remembered(tx)?;
            let ended = work(tx, Some(&incoming))?;
            for (machine, group) in &ended {
                for watch in &group.watches {
                    crate::schedule::cancel_task(tx, &watch.task.id)?;
                    // Here the normal cancellation scan stops the actual job, retrying
                    // if necessary. Elsewhere only the stale record belongs to us.
                    if Some(machine) != here.as_ref() {
                        tx.conn().execute(
                            "UPDATE arc_records SET body = json_set(body, '$.done', json('true'), \
                             '$.owner_lost_at_ms', ?3), \
                             generation = generation + 1 WHERE kind = ?1 AND id = ?2",
                            params![KIND_JOB_MONITORS, watch.task.id, observed_at_ms],
                        )?;
                        tx.conn().execute(
                            "UPDATE jobs SET status = 'dead', generation = generation + 1 \
                             WHERE job_id = ?1 AND machine_id = ?2 AND status = 'running'",
                            params![watch.monitor.job_id, machine],
                        )?;
                    }
                }
                for key in group
                    .turns
                    .iter()
                    .chain(group.watches.iter().flat_map(|w| &w.turns))
                {
                    tx.conn().execute(
                        "UPDATE turn_attempts SET status = 'abandoned', last_error = NULL, \
                         generation = generation + 1 WHERE inbound_key = ?1",
                        [key],
                    )?;
                }
            }
            known.extend(incoming);
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2) ON CONFLICT(key) \
                 DO UPDATE SET body = excluded.body, generation = generation + 1",
                params![LOSSES, serde_json::to_string(&known)?],
            )?;
            Ok(ended)
        })
    }
}
