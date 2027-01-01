//! A watch cancelled while the machine that keeps it couldn't be heard. The decision is saved
//! here at once and goes out in this copy's notes, which wait on the Git remote, so that machine
//! stops the watch and its job whenever it reads them again.

use super::{BEAT, Copies, Note, Peer, lock, monitors, task_run};
use ouro_arc::{ArcError, ArcStore, ScheduledTask, TurnStatus};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const KIND: &str = "watch_cancels";

/// One such decision, kept until its machine's note no longer lists the watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Cancel {
    id: String,
    machine: String,
    at_ms: u64,
}

fn kept(store: &ArcStore) -> ouro_arc::Result<Vec<Cancel>> {
    let rows = store.list(KIND)?.into_iter();
    Ok(rows
        .filter_map(|r| serde_json::from_value(r.body).ok())
        .collect())
}

/// The ids of the watches cancelled here that nothing says have stopped yet.
pub(super) fn ids(store: &ArcStore) -> ouro_arc::Result<BTreeSet<String>> {
    Ok(kept(store)?.into_iter().map(|c| c.id).collect())
}

/// Saves that watch `id`, which `machine` keeps, is cancelled. Saving it again changes nothing.
pub(crate) fn save(store: &ArcStore, id: &str, machine: &str, at_ms: u64) -> Result<(), String> {
    let cancel = Cancel {
        id: id.into(),
        machine: machine.into(),
        at_ms,
    };
    let body = serde_json::to_value(cancel).map_err(|e| e.to_string())?;
    match store.put_record(KIND, id, &body) {
        Ok(_) | Err(ArcError::AlreadyExists { .. }) => Ok(()),
        Err(e) => Err(format!("Not cancelled: it couldn't be saved ({e}).")),
    }
}

impl Copies {
    /// Saves the cancel of watch `id` for `machine` to read, and sends the note now.
    pub(super) fn cancel_later(&self, id: &str, machine: &str) -> Result<(), String> {
        save(&self.store, id, machine, self.clock.now_ms())?;
        // A copy that hears no other writes a note only now and then.
        if self.publish(false).is_err() {
            self.kick();
        }
        Ok(())
    }

    /// Every watch some copy cancelled while its machine couldn't be heard.
    pub(super) fn cancelled_unheard(&self) -> BTreeSet<String> {
        let mut all = ids(&self.store).unwrap_or_default();
        let state = lock(&self.state);
        all.extend(state.peers.values().flat_map(|p| p.note.cancels.clone()));
        all
    }

    /// Cancels here each watch that the other copies' `notes` say was cancelled. One this machine
    /// keeps ends as when it is cancelled here, so asking again gives the matched lines no turn has
    /// had; the next scan stops a job this couldn't.
    pub(super) fn learn_cancels(&self, notes: &[Note]) -> ouro_arc::Result<()> {
        let others = notes.iter().filter(|n| n.machine != self.place.machine);
        let ids: BTreeSet<&String> = others.flat_map(|n| &n.cancels).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let daemon = self.calls.daemon();
        let jobs = daemon.as_ref().and_then(|d| d.job_manager().ok());
        for id in ids {
            let _scan = monitors::scanning();
            let Some(monitor) = monitors::of(&self.store, id) else {
                continue;
            };
            let Some(task) = self.store.get_scheduled_task(id)? else {
                continue;
            };
            let runs_here = monitors::kept_by(&self.store, &task.body, &monitor).is_none();
            if task.body.status == "cancelled" {
                if monitor.owner_lost_at_ms.is_some() {
                    self.store.cancel_scheduled_task(id)?;
                }
                continue;
            }
            if monitor.done && runs_here {
                continue;
            }
            let (mut was, _) = self.store.cancel_scheduled_task_from(id)?;
            // Unsure, it gives the lines: twice is better than never.
            if self.was_cut_off(&was).unwrap_or(true) {
                was.status = "interrupted".into();
            }
            if let (Some(daemon), Some(jobs), true) = (&daemon, &jobs, runs_here) {
                let (redactor, now_ms) = (daemon.redactor(), self.clock.now_ms());
                let root = Some(self.place.bundle.as_path());
                monitors::end_cancelled(jobs, &redactor, root, &was, now_ms);
            }
            self.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "watch_cancelled_elsewhere",
                    Level::Info,
                    self.clock.now_ms(),
                )
                .attr("task_id", id.as_str()),
            );
        }
        Ok(())
    }

    /// Whether a restart cut off the wake that `task` was running before a turn did anything with
    /// its lines, which the scheduler may not have seen to yet. A turn that had finished a step
    /// goes on from there, though its task is cancelled, and one that ended has had them.
    fn was_cut_off(&self, task: &ScheduledTask) -> ouro_arc::Result<bool> {
        if task.status != "running" || task.claimed_at_ms.is_some_and(|at| at >= self.began_ms) {
            return Ok(false);
        }
        let Some(due) = task.next_run_ms else {
            return Ok(true);
        };
        let turn = self.store.poll_turn_attempt(&task_run(&task.id, due))?;
        Ok(turn.is_none_or(|t| t.status != TurnStatus::Completed && !t.has_stepped))
    }

    /// Drops each cancel that its machine has carried out: a note it wrote since doesn't list
    /// the watch.
    pub(super) fn settle_cancels<'a>(
        &self,
        peers: impl Iterator<Item = &'a Peer> + Clone,
    ) -> ouro_arc::Result<()> {
        for cancel in kept(&self.store)? {
            let over = peers.clone().any(|p| {
                p.note.machine == cancel.machine
                    && p.note.watches.is_some()
                    && p.note.at_ms > cancel.at_ms.saturating_add(BEAT)
                    && !p.keeps(&cancel.id)
            });
            if over && let Some(row) = self.store.get_record(KIND, &cancel.id)? {
                self.store.delete_record(KIND, &cancel.id, row.generation)?;
            }
        }
        Ok(())
    }
}
