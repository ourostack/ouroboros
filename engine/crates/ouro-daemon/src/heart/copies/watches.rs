//! Command watches travel in encrypted copy notes. A copy epoch is evidence of work taken, not
//! a lease. Explicit controls travel independently, so a returning owner's unpublished pause wins.

use super::{BEAT, Copies, Note, SILENT, cancels, lock, place_in_line};
use crate::Daemon;
use crate::heart::monitors;
use ouro_arc::{
    JobMonitor, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, MonitorEnd, ScheduledTask, TASK_PAUSED,
    TASK_WATCHING, WakeOn,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CommandWatch {
    pub task: ScheduledTask,
    monitor: JobMonitor,
    source: Option<Value>,
    #[serde(default)]
    pause_group: Option<crate::heart::watch_pause::Stop>,
}

impl CommandWatch {
    /// It never looks, wakes or moves again. One that has only completed or failed may still have
    /// a wake to give.
    fn over(&self) -> bool {
        self.monitor.done || self.task.status == "cancelled"
    }
}

impl Note {
    /// The command watches this note has going, whichever machine's they are.
    fn going(&self) -> impl Iterator<Item = &str> {
        let told = self.command_watches.iter().filter(|w| !w.over());
        let kept = self.watches.iter().flatten().map(String::as_str);
        told.map(|w| w.task.id.as_str()).chain(kept)
    }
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

fn control_rank(watch: &CommandWatch) -> (u64, bool) {
    (
        watch.monitor.control_epoch,
        watch.task.status == TASK_PAUSED && watch.monitor.paused_from.is_some(),
    )
}

fn apply_control(watch: &mut CommandWatch, control: &CommandWatch) {
    if control_rank(control) <= control_rank(watch) {
        return;
    }
    watch.monitor.control_epoch = control.monitor.control_epoch;
    if control.task.status == TASK_PAUSED {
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

fn apply_settings(watch: &mut CommandWatch, set: &CommandWatch) {
    let (from, to) = (&set.monitor, &mut watch.monitor);
    if from.settings_epoch <= to.settings_epoch {
        return;
    }
    to.settings_epoch = from.settings_epoch;
    let ending = to.done || to.wake.as_ref().is_some_and(|w| w.last);
    // It may have woken here since, so the other machine's count can be one it has passed.
    let least = to.wakes.saturating_add(u32::from(!ending));
    to.max_wakes = from.max_wakes.max(least);
    to.expires_at_ms = from.expires_at_ms;
    to.debounce_ms = from.debounce_ms;
    to.portable = from.portable;
    watch.task.target_sense = set.task.target_sense.clone();
    watch.task.target_conversation_id = set.task.target_conversation_id.clone();
}

impl Copies {
    /// The command watches this copy's note tells: those that are going, and its own that are over
    /// only while another machine may still have them going, since that machine would run them again.
    pub(super) fn watches_to_tell(&self) -> ouro_arc::Result<Vec<CommandWatch>> {
        let now = self.clock.now_ms();
        let (going, quiet, hears_all) = {
            let state = lock(&self.state);
            let peers = state.peers.iter();
            let going = peers.map(|(machine, peer)| {
                let ids = peer.note.going().map(String::from);
                (machine.clone(), ids.collect::<HashSet<_>>())
            });
            // One that missed a beat may be restarting, so this is sooner than `alive`. Two beats
            // is the oldest a note gets in ordinary running: each copy tells before it reads.
            // (3 chosen by the agent on #6400, 2027-01-01, from a test with both copies well.)
            let peers = state.peers.values().filter(|p| !p.note.stopped);
            let quiet = peers.filter(|p| now.saturating_sub(p.moved_ms) >= 3 * BEAT);
            (
                going.collect::<BTreeMap<_, _>>(),
                quiet.map(|p| p.moved_ms).max(),
                state.hears_all(now),
            )
        };
        let elsewhere = self.store.elsewhere();
        let mut watches = Vec::new();
        for rec in self.store.list(KIND_JOB_MONITORS)? {
            let monitor: JobMonitor = serde_json::from_value(rec.body)?;
            if monitor.wake_on == WakeOn::Event
                || crate::hands::carry_on::behind(&monitor.job_id, "").is_some()
            {
                continue;
            }
            let Some(task) = self.store.get_scheduled_task(&rec.id)? else {
                continue;
            };
            let pause_group = crate::heart::watch_pause::of(&self.store, &monitor)?;
            let mut watch = CommandWatch {
                task: task.body,
                monitor,
                source: None,
                pause_group,
            };
            let changed = watch.monitor.copy_epoch > 0
                || watch.monitor.control_epoch > 0
                || watch.monitor.settings_epoch > 0
                || watch.monitor.paused_from.is_some();
            let owner = watch.task.machine_id.as_deref();
            let theirs = elsewhere(owner);
            let needed = if theirs {
                // Told back to its owner, so that the owner goes on telling its end until it is
                // known here.
                let told = owner.and_then(|owner| going.get(owner));
                changed && !watch.over() && told.is_none_or(|ids| ids.contains(&rec.id))
            } else {
                // A machine may have taken one over and gone quiet before it could say so. It took
                // none that was made after it was last heard.
                let unheard = || {
                    let made = watch.task.created_at_ms.unwrap_or_default();
                    !hears_all || quiet.is_some_and(|heard| made <= heard.saturating_add(SILENT))
                };
                !watch.over()
                    || going.values().any(|ids| ids.contains(&rec.id))
                    || (changed && unheard())
            };
            if !needed {
                continue;
            }
            let sources = self.store.task_sources(std::slice::from_ref(&watch.task))?;
            watch.source = sources.get(&watch.task.id).cloned();
            watches.push(watch);
        }
        Ok(watches)
    }

    pub(crate) fn take_in_watches(&self, daemon: &Daemon, ready: bool) -> crate::Result<()> {
        self.watch_ready.store(ready, Ordering::SeqCst);
        let now = self.clock.now_ms();
        let mut cancelled = cancels::ids(&self.store)?;
        let (mut theirs, controls, settings) = {
            let state = lock(&self.state);
            let can_take = ready && !state.unsure(now) && state.hears_all(now);
            let mut theirs = BTreeMap::<String, (CommandWatch, bool)>::new();
            let mut controls = BTreeMap::<String, CommandWatch>::new();
            let mut settings = BTreeMap::<String, CommandWatch>::new();
            for peer in state.peers.values() {
                cancelled.extend(peer.note.cancels.iter().cloned());
                for watch in &peer.note.command_watches {
                    let control = controls
                        .entry(watch.task.id.clone())
                        .or_insert_with(|| watch.clone());
                    if control_rank(watch) > control_rank(control) {
                        *control = watch.clone();
                    }
                    let set = settings
                        .entry(watch.task.id.clone())
                        .or_insert_with(|| watch.clone());
                    if watch.monitor.settings_epoch > set.monitor.settings_epoch {
                        *set = watch.clone();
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
            (theirs, controls, settings)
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
                let pause_group = crate::heart::watch_pause::of(&self.store, &monitor)?;
                theirs.insert(
                    id,
                    (
                        CommandWatch {
                            task: task.body,
                            monitor,
                            source: None,
                            pause_group,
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
            if task.as_ref().is_some_and(|t| {
                matches!(
                    t.body.status.as_str(),
                    "running" | "interrupted" | "cancelled"
                )
            }) {
                continue;
            }
            let local = known
                .as_ref()
                .map(|r| serde_json::from_value::<JobMonitor>(r.body.clone()))
                .transpose()
                .map_err(ouro_arc::ArcError::from)?;
            let local_watch =
                local
                    .as_ref()
                    .zip(task.as_ref())
                    .map(|(monitor, task)| CommandWatch {
                        monitor: monitor.clone(),
                        task: task.body.clone(),
                        source: None,
                        pause_group: None,
                    });
            let mine = task.as_ref().and_then(|t| t.body.machine_id.as_deref())
                == Some(self.place.machine.as_str());
            let new_owner = local_watch
                .as_ref()
                .is_some_and(|local| owner_rank(&watch) > owner_rank(local));
            if let Some(local) = &local_watch {
                if owner_rank(local) > owner_rank(&watch)
                    || (mine && owner_rank(local) == owner_rank(&watch))
                {
                    watch = local.clone();
                    take = false;
                } else {
                    apply_control(&mut watch, local);
                    apply_settings(&mut watch, local);
                }
            }
            if let Some(control) = controls.get(&id) {
                apply_control(&mut watch, control);
                if let Some(group) = &control.pause_group {
                    crate::heart::watch_pause::learn(&self.store, group)?;
                }
            }
            if let Some(group) = &watch.pause_group {
                crate::heart::watch_pause::learn(&self.store, group)?;
            }
            if let Some(set) = settings.get(&id) {
                apply_settings(&mut watch, set);
            }
            let can_take = take
                && !daemon.is_paused()
                && ready
                && watch.task.enabled
                && watch.task.status != TASK_PAUSED
                && local
                    .as_ref()
                    .is_none_or(|m| m.copy_epoch <= watch.monitor.copy_epoch);
            if !can_take && watch.monitor.copy_epoch == 0 {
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
