//! Command watches travel in the same encrypted notes as tasks. A newer copy epoch is evidence
//! of work already taken, not a lease: the old owner relinquishes its job when it reads it.

use super::{Copies, lock, place_in_line};
use crate::Daemon;
use crate::heart::monitors;
use ouro_arc::{
    ArcStore, JobMonitor, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, MonitorEnd, ScheduledTask,
    TASK_WATCHING, WakeOn,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CommandWatch {
    pub task: ScheduledTask,
    monitor: JobMonitor,
    source: Option<Value>,
}

pub(super) fn notes(store: &ArcStore) -> ouro_arc::Result<Vec<CommandWatch>> {
    let mut watches = Vec::new();
    for rec in store.list(KIND_JOB_MONITORS)? {
        let monitor: JobMonitor = serde_json::from_value(rec.body)?;
        if monitor.wake_on == WakeOn::Event
            || crate::hands::carry_on::behind(&monitor.job_id, "").is_some()
        {
            continue;
        }
        let Some(task) = store.get_scheduled_task(&rec.id)? else {
            continue;
        };
        if store.elsewhere()(task.body.machine_id.as_deref()) {
            continue;
        }
        let sources = store.task_sources(std::slice::from_ref(&task.body))?;
        watches.push(CommandWatch {
            source: sources.get(&task.id).cloned(),
            task: task.body,
            monitor,
        });
    }
    Ok(watches)
}

impl Copies {
    pub(crate) fn take_in_watches(&self, daemon: &Daemon, ready: bool) -> crate::Result<()> {
        self.watch_ready.store(ready, Ordering::SeqCst);
        let now = self.clock.now_ms();
        let theirs = {
            let state = lock(&self.state);
            let can_take = ready && !state.unsure(now) && state.hears_all(now);
            let mut theirs = BTreeMap::<String, (CommandWatch, bool)>::new();
            for peer in state.peers.values() {
                for watch in &peer.note.command_watches {
                    let home = watch.task.machine_id.as_deref();
                    if home != Some(peer.note.machine.as_str()) {
                        continue;
                    }
                    let first = state
                        .peers
                        .values()
                        .filter(|p| p.alive(now) && p.note.takes_command_watches)
                        .all(|p| {
                            place_in_line(&self.place.machine, &watch.task.id)
                                < place_in_line(&p.note.machine, &watch.task.id)
                        });
                    let take = can_take
                        && !peer.alive(now)
                        && first
                        && !watch.monitor.done
                        && watch.task.enabled
                        && matches!(watch.task.status.as_str(), TASK_WATCHING | "active");
                    let rank = |w: &CommandWatch| {
                        (
                            w.monitor.copy_epoch,
                            std::cmp::Reverse(place_in_line(
                                w.task.machine_id.as_deref().unwrap_or_default(),
                                &w.task.id,
                            )),
                        )
                    };
                    let entry = theirs.entry(watch.task.id.clone());
                    match entry {
                        std::collections::btree_map::Entry::Vacant(e) => {
                            e.insert((watch.clone(), take));
                        }
                        std::collections::btree_map::Entry::Occupied(mut e)
                            if rank(watch) > rank(&e.get().0) =>
                        {
                            e.insert((watch.clone(), take));
                        }
                        _ => {}
                    }
                }
            }
            theirs.into_values().collect::<Vec<_>>()
        };
        for (mut watch, take) in theirs {
            let id = watch.task.id.clone();
            let known = self.store.get_record(KIND_JOB_MONITORS, &id)?;
            let task = self.store.get_scheduled_task(&id)?;
            let local = known
                .as_ref()
                .map(|r| serde_json::from_value::<JobMonitor>(r.body.clone()))
                .transpose()
                .map_err(ouro_arc::ArcError::from)?;
            let local_epoch = local.as_ref().map_or(0, |m| m.copy_epoch);
            let home = task.as_ref().and_then(|t| t.body.machine_id.as_deref());
            let mine = home == Some(self.place.machine.as_str());
            let newer = watch.monitor.copy_epoch > local_epoch
                || (watch.monitor.copy_epoch == local_epoch
                    && home.is_some_and(|home| {
                        home != watch.task.machine_id.as_deref().unwrap_or_default()
                            && place_in_line(
                                watch.task.machine_id.as_deref().unwrap_or_default(),
                                &id,
                            ) < place_in_line(home, &id)
                    }));
            if mine && !newer {
                continue;
            }
            let can_take = take
                && watch.monitor.copy_epoch >= local_epoch
                && !daemon.is_paused()
                && ready
                && task.as_ref().is_none_or(|t| {
                    t.body.status != "cancelled" && t.body.status != ouro_arc::TASK_PAUSED
                });
            let same_owner = !mine
                && home == watch.task.machine_id.as_deref()
                && local_epoch == watch.monitor.copy_epoch;
            if !newer && !can_take && !same_owner && local.is_some() {
                continue;
            }
            if task.as_ref().is_some_and(|t| t.body.status == "cancelled")
                && watch.task.status != "cancelled"
            {
                continue;
            }
            if !can_take
                && local.as_ref() == Some(&watch.monitor)
                && task.as_ref().is_some_and(|t| t.body == watch.task)
            {
                continue;
            }
            if mine
                && newer
                && let Some(local) = &local
            {
                let state = daemon.ensure_state()?;
                monitors::end_job(&state.jobs, &local.job_id)
                    .map_err(crate::DaemonError::InvalidActionInput)?;
            }
            if can_take {
                watch.monitor.copy_epoch =
                    watch.monitor.copy_epoch.checked_add(1).ok_or_else(|| {
                        crate::DaemonError::InvalidActionInput("watch copy epoch overflow".into())
                    })?;
                watch.task.machine_id = Some(self.place.machine.clone());
                watch.task.claim_token = None;
                watch.task.claimed_at_ms = None;
                if watch.monitor.portable {
                    watch.monitor.job_id =
                        format!("unstarted-copy-watch-{id}-{}", watch.monitor.copy_epoch);
                    watch.monitor.cwd = daemon.bundle().root().to_string_lossy().into_owned();
                    watch.monitor.offset = 0;
                    watch.monitor.resume_job = true;
                    watch.monitor.next_start_ms = None;
                } else {
                    watch.monitor.copy_reason = Some("its computer stopped answering; the command was not declared portable (it may change something or need that computer's files, directory or sign-in), so it was not run again. Check the original condition before setting a new watch".into());
                    watch.monitor.ended = Some(MonitorEnd {
                        reason: "cannot_move".into(),
                        exit_code: None,
                    });
                    if watch.monitor.wake.is_none() {
                        watch.monitor.wake = monitors::next_wake(&mut watch.monitor, now);
                    }
                    if let Some(wake) = &mut watch.monitor.wake {
                        wake.last = true;
                    }
                    watch.monitor.resume_job = false;
                }
                daemon.telemetry_sink().emit(
                    TelemetryEvent::new("copies", "command_watch_taken", Level::Info, now)
                        .attr("watch_id", id.as_str())
                        .attr("portable", watch.monitor.portable),
                );
            }
            let monitor_body =
                serde_json::to_value(&watch.monitor).map_err(ouro_arc::ArcError::from)?;
            let task_body = serde_json::to_value(&watch.task).map_err(ouro_arc::ArcError::from)?;
            self.store.transaction(|tx| {
                match &known {
                    Some(rec) => {
                        tx.cas_update(KIND_JOB_MONITORS, &id, rec.generation, &monitor_body)?
                    }
                    None => tx.put_record(KIND_JOB_MONITORS, &id, &monitor_body)?,
                };
                match &task {
                    Some(rec) => {
                        tx.cas_update(KIND_SCHEDULED_TASKS, &id, rec.generation, &task_body)?
                    }
                    None => tx.put_record(KIND_SCHEDULED_TASKS, &id, &task_body)?,
                };
                Ok(())
            })?;
            if let Some(source) = &watch.source {
                self.store.learn_task_source(&watch.task, source)?;
            }
        }
        Ok(())
    }
}
