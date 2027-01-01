//! Command watches travel in encrypted copy notes. A copy epoch is evidence of work taken, not
//! a lease. Explicit controls travel independently, so a returning owner's unpublished pause wins.

use super::{Copies, cancels, lock, place_in_line};
use crate::Daemon;
use crate::heart::monitors;
use ouro_arc::{
    ArcStore, JobMonitor, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, MonitorEnd, ScheduledTask,
    TASK_PAUSED, TASK_WATCHING, WakeOn,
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
        if store.elsewhere()(task.body.machine_id.as_deref())
            && monitor.control_epoch == 0
            && monitor.paused_from.is_none()
            && monitor.copy_seen.is_empty()
        {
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

fn owner_rank(watch: &CommandWatch) -> (u64, std::cmp::Reverse<[u8; 32]>) {
    (
        watch.monitor.copy_epoch,
        std::cmp::Reverse(place_in_line(
            watch.task.machine_id.as_deref().unwrap_or_default(),
            &watch.task.id,
        )),
    )
}

/// Of each watch that changed machines, the machine that has it, by the newest word of `notes` and
/// of this copy's own row, which can lag behind them.
pub(super) fn taken<'a>(
    store: &ArcStore,
    notes: impl Iterator<Item = &'a super::Note>,
) -> ouro_arc::Result<BTreeMap<String, String>> {
    let mut newest = BTreeMap::<String, CommandWatch>::new();
    let mut hear = |watch: CommandWatch| {
        let id = watch.task.id.clone();
        if newest
            .get(&id)
            .is_none_or(|known| owner_rank(&watch) > owner_rank(known))
        {
            newest.insert(id, watch);
        }
    };
    for note in notes {
        let own = |w: &&CommandWatch| w.task.machine_id.as_ref() == Some(&note.machine);
        note.command_watches
            .iter()
            .filter(own)
            .cloned()
            .for_each(&mut hear);
    }
    for (id, monitor) in monitors::all(store) {
        if monitor.copy_epoch > 0
            && let Some(task) = store.get_scheduled_task(&id)?
        {
            hear(CommandWatch {
                task: task.body,
                monitor,
                source: None,
            });
        }
    }
    let moved = newest.into_iter().filter(|(_, w)| w.monitor.copy_epoch > 0);
    Ok(moved
        .filter_map(|(id, w)| Some((id, w.task.machine_id?)))
        .collect())
}

fn control_rank(watch: &CommandWatch) -> (u64, bool) {
    (
        watch.monitor.control_epoch,
        holds_pause(watch) && watch.monitor.paused_from.is_some(),
    )
}

fn holds_pause(watch: &CommandWatch) -> bool {
    watch.task.status == TASK_PAUSED
        || (watch.monitor.owner_lost_at_ms.is_some() && watch.monitor.paused_from.is_some())
}

fn apply_control(watch: &mut CommandWatch, control: &CommandWatch) {
    merge_history(&mut watch.monitor, &control.monitor);
    if control_rank(control) <= control_rank(watch) {
        return;
    }
    watch.monitor.control_epoch = control.monitor.control_epoch;
    if holds_pause(control) {
        watch.monitor.paused_from = control.monitor.paused_from.clone();
        watch.monitor.resume_job = true;
        watch.task.status = TASK_PAUSED.into();
        watch.task.enabled = false;
        watch.task.next_run_ms = None;
    } else if let Some(position) = watch.monitor.paused_from.take() {
        watch.task.status = position.status;
        watch.task.next_run_ms = position.next_run_ms;
        watch.task.enabled = matches!(watch.task.status.as_str(), TASK_WATCHING | "active");
    }
}

fn merge_history(watch: &mut JobMonitor, known: &JobMonitor) {
    for hash in &known.copy_seen {
        if !watch.copy_seen.contains(hash) {
            watch.copy_seen.push(hash.clone());
        }
        if known.copy_epoch > 0 && !watch.copy_inherited.contains(hash) {
            watch.copy_inherited.push(hash.clone());
        }
    }
    for hash in &known.copy_inherited {
        if !watch.copy_inherited.contains(hash) {
            watch.copy_inherited.push(hash.clone());
        }
    }
    watch.wakes = watch.wakes.max(known.wakes);
    watch.uncounted_wakes = watch.uncounted_wakes.max(known.uncounted_wakes);
    if watch.wakes >= watch.max_wakes
        && let Some(wake) = &mut watch.wake
    {
        wake.last = true;
    }
}

fn discard_settled_matches(watch: &mut JobMonitor, known: &JobMonitor) {
    let settled = |line: &String| {
        let hash = monitors::line_hash(line);
        ((known.copy_epoch > 0 && known.copy_seen.contains(&hash))
            || known.copy_inherited.contains(&hash))
            && !known.matched.contains(line)
            && !known.repeats.contains(line)
            && !known
                .wake
                .as_ref()
                .is_some_and(|wake| wake.lines.contains(line) || wake.repeats.contains(line))
    };
    watch.matched.retain(|line| !settled(line));
    watch.repeats.retain(|line| !settled(line));
}

impl Copies {
    pub(crate) fn take_in_watches(&self, daemon: &Daemon, ready: bool) -> crate::Result<()> {
        self.watch_ready.store(ready, Ordering::SeqCst);
        let now = self.clock.now_ms();
        let mut cancelled = cancels::ids(&self.store)?;
        let (mut theirs, controls) = {
            let state = lock(&self.state);
            let can_take = ready && !state.unsure(now) && state.hears_all(now);
            let mut theirs = BTreeMap::<String, (CommandWatch, bool)>::new();
            let mut controls = BTreeMap::<String, CommandWatch>::new();
            for peer in state.peers.values() {
                cancelled.extend(peer.note.cancels.iter().cloned());
                for watch in &peer.note.command_watches {
                    let control = controls
                        .entry(watch.task.id.clone())
                        .or_insert_with(|| watch.clone());
                    if control_rank(watch) > control_rank(control) {
                        let previous = std::mem::replace(control, watch.clone());
                        merge_history(&mut control.monitor, &previous.monitor);
                    } else {
                        merge_history(&mut control.monitor, &watch.monitor);
                    }
                    if watch.task.machine_id.as_deref() != Some(peer.note.machine.as_str()) {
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
                    let entry = theirs
                        .entry(watch.task.id.clone())
                        .or_insert_with(|| (watch.clone(), take));
                    if owner_rank(watch) > owner_rank(&entry.0) {
                        *entry = (watch.clone(), take);
                    }
                }
            }
            (theirs, controls)
        };
        for id in controls
            .keys()
            .filter(|id| !theirs.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>()
        {
            if let (Some(task), Some(rec)) = (
                self.store.get_scheduled_task(&id)?,
                self.store.get_record(KIND_JOB_MONITORS, &id)?,
            ) {
                let monitor = serde_json::from_value(rec.body).map_err(ouro_arc::ArcError::from)?;
                theirs.insert(
                    id,
                    (
                        CommandWatch {
                            task: task.body,
                            monitor,
                            source: None,
                        },
                        false,
                    ),
                );
            }
        }
        for (id, (mut watch, mut take)) in theirs {
            let known = self.store.get_record(KIND_JOB_MONITORS, &id)?;
            let task = self.store.get_scheduled_task(&id)?;
            if cancelled.contains(&id) {
                continue;
            }
            let local = known
                .as_ref()
                .map(|r| serde_json::from_value::<JobMonitor>(r.body.clone()))
                .transpose()
                .map_err(ouro_arc::ArcError::from)?;
            let mine = task.as_ref().and_then(|t| t.body.machine_id.as_deref())
                == Some(self.place.machine.as_str());
            let returned_owner = !mine
                && task.as_ref().is_some_and(|t| t.body.status == "cancelled")
                && local
                    .as_ref()
                    .and_then(|m| m.owner_lost_at_ms)
                    .is_some_and(|lost| {
                        lock(&self.state).peers.values().any(|peer| {
                            watch.task.machine_id.as_ref() == Some(&peer.note.machine)
                                && peer.alive(now)
                                && peer.moved_ms >= lost
                        })
                    });
            if task.as_ref().is_some_and(|t| {
                (mine && matches!(t.body.status.as_str(), "running" | "interrupted"))
                    || (t.body.status == "cancelled" && !returned_owner)
            }) {
                continue;
            }
            let local_watch =
                local
                    .as_ref()
                    .zip(task.as_ref())
                    .map(|(monitor, task)| CommandWatch {
                        monitor: monitor.clone(),
                        task: task.body.clone(),
                        source: None,
                    });
            let new_owner = local_watch
                .as_ref()
                .is_some_and(|local| owner_rank(&watch) > owner_rank(local));
            if let Some(local) = &local_watch {
                if !returned_owner
                    && (owner_rank(local) > owner_rank(&watch)
                        || (mine && owner_rank(local) == owner_rank(&watch)))
                {
                    watch = local.clone();
                    take = false;
                } else {
                    apply_control(&mut watch, local);
                }
            }
            if returned_owner && let Some(local) = &local {
                discard_settled_matches(&mut watch.monitor, local);
            }
            if let Some(control) = controls.get(&id) {
                apply_control(&mut watch, control);
            }
            for known in lock(&self.state).peers.values().flat_map(|peer| {
                peer.note
                    .command_watches
                    .iter()
                    .filter(|known| known.task.id == id)
            }) {
                discard_settled_matches(&mut watch.monitor, &known.monitor);
            }
            let can_take = take
                && !daemon.is_paused()
                && ready
                && watch.task.enabled
                && watch.task.status != TASK_PAUSED
                && local
                    .as_ref()
                    .is_none_or(|m| m.copy_epoch <= watch.monitor.copy_epoch);
            if !can_take
                && watch.monitor.copy_epoch == 0
                && local_watch.is_none()
                && !returned_owner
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
                && new_owner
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
            daemon.mark_snapshots_dirty();
            self.kick();
        }
        Ok(())
    }
}
