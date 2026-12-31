//! Job monitors: a background job started with `shell`'s `wake_on`, watched here with no model
//! turn ([`scan`]). The scheduler scans every second, and when a monitor fires it ticks at once,
//! so the wake runs within about a second of the job exiting or printing a matching line.
//!
//! Each monitor wakes the agent through its one-shot scheduled task, kept in status
//! [`TASK_WATCHING`] until it fires: the scan makes the task `active` and due now, and the
//! scheduler runs it like any other, so a wake reaches its chat, waits while that chat is busy and
//! leaves a receipt. While the turn that started a job still runs, the wake is held for it
//! ([`OwnJobs`]): that turn reads it at its next step and no other turn starts. If the turn stops
//! before it has finished, the next scan wakes the agent as usual. A match that lands while a wake is
//! queued or running is kept, and wakes the agent again once that turn ends, if wakes are left.
//! After its last wake (by default the first) the job's process group is stopped. A job still
//! running at its expiry is stopped, and the agent hears it expired. A job whose process vanished
//! without exiting (a reboot), or a standing watch whose command was killed outright (as macOS does
//! when memory runs out), is started again, up to [`MAX_RELAUNCHES`] times, and after that
//! the agent hears it crashed: the same command, which already passed the turn's hooks and
//! policy when it was first started, run again under the policy alone. When it can't be started
//! right now, it is tried again every [`START_AGAIN_MS`], up to [`MAX_FAILED_STARTS`] times. A job the agent or a
//! person killed through its job tools ends its monitor quietly. A wake whose turn failed, or was
//! cut off by a restart, runs again, up to [`MAX_WAKE_ATTEMPTS`] times. While the daemon is
//! paused, only the jobs of cancelled or explicitly paused monitors are seen to.
//!
//! A command started again, there or when a paused watch resumes, may print what it printed
//! before. A line it prints no more often than its earlier runs did wakes the agent marked as
//! maybe old news, and that wake counts for none of `max_wakes`: nothing here can tell a repeat
//! from the same thing happening again, so the agent is told. The agent can also ask for the
//! command to be started again ([`restart`]), from the watch's own wake turn too.
//!
//! Everything a monitor knows is in `ouro.db`, and the job outlives a daemon restart, so a
//! restarted daemon reads on from where the last one stopped. Losses of a job count together only
//! until it has run for [`RAN_WELL_MS`] since it was last started.

use crate::Daemon;
use crate::heart::obligations;
use crate::proprioception::card_words::CardDesks;
use crate::senses::events::{heard_to_ms, undated};
use ouro_arc::{
    ArcStore, JobMonitor, JobRecord, JobStatus, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS,
    MonitorEnd, MonitorWake, Record, ScheduledTask, TASK_PAUSED, TASK_WATCHING, WakeOn,
    WatchPosition, bundle_db_path, format_iso8601_utc,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{ContentBlock, Message, OsRng, Role, ToolCall, random_hex};
use ouro_hands::jobs::{JobGroups, JobProcess};
use ouro_hands::{JobError, JobManager};
use ouro_mind::now::NEWS_PREFIX;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

mod observation;
pub(crate) use observation::Observation;

/// Times a job whose process vanished is started again before its monitor reports a crash.
pub const MAX_RELAUNCHES: u32 = 3;
/// A command seen running this long after it was started again has run well: losing it later is a
/// new loss, with all its tries.
// 30 min: agent slugger-mini 2026-12-28, ouroboros#4406's watch ran 1 to 4 hours between losses; guess
pub const RAN_WELL_MS: u64 = 30 * 60_000;
/// How long after a command couldn't be started again the next try is made.
// 1 min: agent slugger-mini 2026-12-29, ouroboros#4762, a Mac out of process slots needs no more load; guess
pub const START_AGAIN_MS: u64 = 60_000;
/// Times in a row a command can fail to start before the agent hears it crashed.
// 60 (an hour): agent slugger-mini 2026-12-29, ouroboros#4762, outlasts a shortage, and a folder that's gone is still told; guess
pub const MAX_FAILED_STARTS: u32 = 60;
/// Most log bytes read per monitor per scan; a faster job is read on over the next scans.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;
/// A line longer than this with no newline yet is read as it stands.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// Times a wake whose turn failed or was cut off by a restart is run again.
const MAX_WAKE_ATTEMPTS: u32 = 3;
/// Matching lines a wake carries: the latest.
pub(super) const MAX_MATCHED: usize = 20;
/// Lines of earlier runs a watch still knows when they're printed again: the last run's first,
/// since a rerun begins with those. A repeat past these counts as a wake, as all of them did before.
// 1000: agent slugger-mini 2026-12-27, keeps the record near 20 KB, it's saved at each match; guess
const MAX_TO_REPEAT: usize = 1_000;
/// Matching lines a cancelled watch's answer carries: the latest.
// 1,000 lines: the agent on #4462 12-28, so a burst is given whole but a job printing nothing but
// matches can't fill the database; guess, not measured
const MAX_LAST_MATCHED: usize = 1_000;
/// How long those lines are together, so that long ones still fit in the turn that asked.
// 100,000 bytes: agent slugger-mini on #4462 12-29, about 25,000 tokens; guess, not measured
const MAX_LAST_BYTES: usize = 100_000;
/// How much of the job's output a wake carries.
const TAIL_BYTES: usize = 1_500;

/// What one [`scan`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Ids of the tasks woken.
    pub fired: Vec<String>,
    pub errors: Vec<String>,
}

/// Reads every live monitor's job once and wakes the tasks whose condition holds.
pub fn scan(daemon: &Daemon, now_ms: u64) -> Scan {
    let scan = scan_all(daemon, now_ms).unwrap_or_else(|e| Scan {
        fired: Vec::new(),
        errors: vec![e.to_string()],
    });
    if !scan.fired.is_empty() {
        daemon.mark_snapshots_dirty();
    }
    scan
}

fn scan_all(daemon: &Daemon, now_ms: u64) -> crate::Result<Scan> {
    let mut scan = Scan::default();
    let mut checks = Checks::default();
    if !bundle_db_path(daemon.bundle().root()).exists() {
        return Ok(scan);
    }
    let state = daemon.ensure_state()?;
    let _scanning = scanning();
    let (arc, jobs) = (&*state.arc, &*state.jobs);
    for rec in arc.list(KIND_JOB_MONITORS)? {
        let stepped = match serde_json::from_value::<JobMonitor>(rec.body) {
            Ok(monitor) if monitor.done => Ok(()),
            Ok(mut monitor) => {
                monitor.last_scan_ms = arc.last_monitor_scan(&rec.id).or(monitor.last_scan_ms);
                if let Some(at) = monitor.last_scan_ms {
                    checks.times.insert(rec.id.clone(), at);
                }
                step(
                    daemon,
                    arc,
                    jobs,
                    &rec.id,
                    rec.generation,
                    monitor,
                    now_ms,
                    &mut scan,
                    &mut checks,
                )
            }
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = stepped {
            scan.errors.push(format!("job watch `{}`: {e}", rec.id));
        }
    }
    arc.replace_monitor_scans(checks.times);
    if !daemon.is_paused() {
        let quiet = daemon.bundle().agent.scheduler.detached_turn_idle_minutes;
        let quiet_ms = quiet.saturating_mul(60_000);
        super::hand_off::scan(arc, &daemon.redactor(), now_ms, quiet_ms, &mut scan)?;
    }
    Ok(scan)
}

#[derive(Default)]
struct Checks {
    groups: JobGroups,
    times: HashMap<String, u64>,
}

/// Ends a job, if it is one of this machine's. One that couldn't be ended is tried again.
fn end_job(jobs: &JobManager, id: &str) -> Result<(), String> {
    match jobs.kill(id) {
        Ok(_) | Err(JobError::Unknown(_) | JobError::Elsewhere(..)) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn step(
    daemon: &Daemon,
    arc: &ArcStore,
    jobs: &JobManager,
    id: &str,
    generation: u64,
    mut monitor: JobMonitor,
    now_ms: u64,
    scan: &mut Scan,
    checks: &mut Checks,
) -> Result<(), String> {
    let mut kept = monitor.clone();
    let Some(task_rec) = arc.get_scheduled_task(id).map_err(|e| e.to_string())? else {
        if daemon.is_paused() {
            return Ok(());
        }
        // Its task was deleted: nothing is left to wake.
        end_job(jobs, &monitor.job_id)?;
        monitor.done = true;
        return save(arc, id, generation, &monitor, None).map_err(|e| e.to_string());
    };
    let mut task = task_rec.body.clone();
    if kept_by(arc, &task, &monitor).is_some() {
        // The machine that runs its job watches it.
        return Ok(());
    }
    if task.status == TASK_PAUSED {
        // The engine may have stopped after saving the pause but before stopping the job.
        return stop_paused_job(jobs, &monitor);
    }
    if task.status == "cancelled" {
        end_job(jobs, &monitor.job_id)?;
        monitor.done = true;
        monitor.paused_from = None;
        monitor.resume_job = false;
        monitor.start_again = false;
    } else if daemon.is_paused() {
        return Ok(());
    } else {
        // A final wake can still be queued. Losing its stopped job mustn't start it again.
        let caught_up = monitor.wake.as_ref().is_some_and(|w| w.last)
            || follow_job(daemon, jobs, &mut monitor, &task, now_ms, &checks.groups);
        after_turn(&mut task, &mut monitor, now_ms);
        if monitor.done {
            // Its job may not have been stopped when it woke.
            end_job(jobs, &monitor.job_id)?;
        }
        // An ended job's output is read to its end before it wakes, so no match is lost.
        let ready = caught_up
            || (monitor.ended.is_none()
                && !monitor.resume_job
                && (monitor.wake_on == WakeOn::Event
                    || jobs
                        .status(&monitor.job_id)
                        .is_ok_and(|job| job.status == JobStatus::Running)));
        if task.status == TASK_WATCHING && monitor.wake.is_none() && !monitor.done && ready {
            match next_wake(&mut monitor, now_ms) {
                Some(mut wake) => {
                    let job = jobs.status(&monitor.job_id).ok();
                    if wake.last {
                        monitor.resume_job = false;
                        monitor.start_again = false;
                    }
                    if wake.last && job.as_ref().is_some_and(|j| j.status == JobStatus::Running) {
                        let _ = jobs.kill(&monitor.job_id);
                    }
                    wake.tail = job.map_or_else(String::new, |j| {
                        daemon.redactor().redact(&jobs.log_tail(&j, TAIL_BYTES))
                    });
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new("scheduler", "monitor_fired", Level::Info, now_ms)
                            .attr("task_id", id)
                            .attr("job_id", monitor.job_id.as_str())
                            .attr("reason", wake.reason.as_str())
                            .attr("wakes", monitor.wakes)
                            .attr("repeats", wake.repeats.len())
                            .attr("last", wake.last),
                    );
                    monitor.wake = Some(wake);
                }
                // Killed by the agent or a person, with nothing matched to tell: end quietly.
                None if monitor.ended.is_some() => {
                    monitor.done = true;
                    task.status = "cancelled".into();
                    task.enabled = false;
                }
                None => {}
            }
        }
        if task.status == TASK_WATCHING
            && monitor.wake.is_some()
            && !starter_still_runs(arc, &monitor, &task)
        {
            task.status = "active".into();
            task.enabled = true;
            task.next_run_ms = Some(now_ms);
            scan.fired.push(id.to_string());
        }
    }
    // Save the first check and transitions (in particular the last check before a freeze).
    // Quiet scans share their exact time with readers without a write every second.
    if kept.last_scan_ms.is_some() {
        kept.last_scan_ms = monitor.last_scan_ms;
    }
    if let Some(at) = monitor.last_scan_ms {
        checks.times.insert(id.into(), at);
    } else {
        checks.times.remove(id);
    }
    if monitor == kept && task == task_rec.body {
        return Ok(());
    }
    let started = kept.job_id != monitor.job_id;
    if started && task.title == format!("Watch {}: wake {}", kept.job_id, task.schedule) {
        task.title = format!("Watch {}: wake {}", monitor.job_id, task.schedule);
    }
    let changed = (started || task != task_rec.body).then_some((task_rec.generation, &task));
    let Err(e) = save(arc, id, generation, &monitor, changed) else {
        return Ok(());
    };
    // The watch's turn may have ended while the command was starting. Another process may also
    // have paused or cancelled the watch: then the new job goes.
    if started && !save_over_newer_task(arc, id, generation, &monitor, &task_rec, &task) {
        end_job(jobs, &monitor.job_id)?;
    } else if started {
        return Ok(());
    }
    Err(e.to_string())
}

/// Keeps a watch whose command was just started, when its task has moved on from `read` since:
/// stopping the new job would lose what it has printed. Only the task's title is this scan's to
/// change then. False when the watch is over or paused, or its own record has changed.
fn save_over_newer_task(
    arc: &ArcStore,
    id: &str,
    generation: u64,
    monitor: &JobMonitor,
    read: &Record<ScheduledTask>,
    wanted: &ScheduledTask,
) -> bool {
    let renamed = ScheduledTask {
        title: wanted.title.clone(),
        ..read.body.clone()
    };
    let mut tried = read.generation;
    while renamed == *wanted
        && let Ok(Some(newer)) = arc.get_scheduled_task(id)
        && newer.generation != tried
        && !matches!(newer.body.status.as_str(), TASK_PAUSED | "cancelled")
    {
        tried = newer.generation;
        let mut task = newer.body;
        if task.title == read.body.title {
            task.title.clone_from(&wanted.title);
        }
        if save(arc, id, generation, monitor, Some((tried, &task))).is_ok() {
            return true;
        }
    }
    false
}

/// Keep the task's exact place: a completed turn can still have a standing watch.
pub(super) fn pause(
    jobs: &JobManager,
    task: &mut ScheduledTask,
    watch: &mut JobMonitor,
) -> Result<(), String> {
    if task.status == "running"
        || (task.status == TASK_WATCHING
            && watch.wake.is_some()
            && starter_still_runs(jobs.store(), watch, task))
    {
        let instead = if watch.wake_on == WakeOn::Event {
            ""
        } else {
            " To load a script you changed, use status `restart` now, with no pause."
        };
        return Err(format!(
            "Watch `{}` is already in a wake turn, so it can't be paused yet.{instead} To hold the \
             watch, set `paused` from a later turn after this one finishes.",
            task.id
        ));
    }
    if watch.wake_on != WakeOn::Event
        && watch.ended.is_none()
        && !watch.wake.as_ref().is_some_and(|w| w.last)
        && !watch.resume_job
    {
        match jobs.status(&watch.job_id) {
            Ok(job) if job.status == JobStatus::Killed => {
                return Err(format!(
                    "Watch `{}` was stopped. Set a new watch instead.",
                    task.id
                ));
            }
            // One waiting to be started again hasn't finished: it still is after the pause.
            Ok(job)
                if job.status == JobStatus::Exited
                    && watch.next_start_ms.is_none()
                    && !jobs.ended_by_restart(&job) =>
            {
                watch.ended = Some(MonitorEnd {
                    reason: "exited".into(),
                    exit_code: job.exit_code,
                });
            }
            Ok(_) | Err(JobError::Unknown(_)) => watch.resume_job = true,
            Err(e) => return Err(e.to_string()),
        }
    }
    watch.last_scan_ms = jobs
        .store()
        .last_monitor_scan(&task.id)
        .or(watch.last_scan_ms);
    watch.paused_from = Some(WatchPosition {
        status: std::mem::replace(&mut task.status, TASK_PAUSED.into()),
        next_run_ms: task.next_run_ms.take(),
    });
    task.enabled = false;
    Ok(())
}

pub(super) fn resume(
    jobs: &JobManager,
    task: &mut ScheduledTask,
    watch: &mut JobMonitor,
    now_ms: u64,
) -> Result<(), String> {
    let position = watch.paused_from.take().ok_or(
        "The watch's saved position is missing. Check list_scheduled_tasks before replacing it.",
    )?;
    task.status = position.status;
    task.next_run_ms = position.next_run_ms;
    task.enabled = matches!(task.status.as_str(), TASK_WATCHING | "active");
    // Ordinary event lines have no timestamp. After expiry only previously confirmed matches
    // can be attributed to this watch, not a backlog that may have arrived after the deadline.
    if watch.wake_on == WakeOn::Event && now_ms >= watch.expires_at_ms {
        watch.ended = Some(MonitorEnd {
            reason: "expired".into(),
            exit_code: None,
        });
    }
    // The job can finish by itself after the pause was saved and before the pause stopped it. That
    // end is told whatever the time, so the board counts on it as it does on one noted at the
    // pause. Before the expiry, the scan decides whether a killed command starts again. One told
    // to start again does so, whatever became of the old command.
    if watch.resume_job
        && !(watch.start_again && now_ms < watch.expires_at_ms)
        && watch.ended.is_none()
        && !watch.wake.as_ref().is_some_and(|w| w.last)
        && let Ok(job) = jobs.status(&watch.job_id)
        && job.status == JobStatus::Exited
        && !jobs.ended_by_restart(&job)
        && (now_ms >= watch.expires_at_ms || job.exit_code != Some(128 + 9))
    {
        watch.resume_job = false;
        watch.ended = Some(MonitorEnd {
            reason: "exited".into(),
            exit_code: job.exit_code,
        });
    }
    Ok(())
}

/// Asks for the watch's command to be started again from the top. [`follow_job`] does it, so it
/// needs no turn, survives a restart of the daemon and reads the old job's output to its end
/// first. The wake whose turn may be asking for this stays as it is.
pub(super) fn start_afresh(
    jobs: &JobManager,
    id: &str,
    watch: &mut JobMonitor,
    now_ms: u64,
) -> Result<(), String> {
    // A command that ended makes its wake the last, whatever wakes are left.
    let last = watch.wake.as_ref().is_some_and(|w| w.last);
    // `exit` waits for the end itself, so that is still told. For `line` it's no news any more.
    let end_untold = watch.wake_on == WakeOn::Exit
        && !last
        && match &watch.ended {
            Some(end) => end.reason != "stopped",
            None => jobs
                .status(&watch.job_id)
                .is_ok_and(|j| j.status == JobStatus::Exited && !jobs.ended_by_restart(&j)),
        };
    let why = if watch.wake_on == WakeOn::Event {
        "it waits for events and runs no command."
    } else if last && watch.wakes >= watch.max_wakes {
        "this wake is its last, so the watch is ending. Set a new watch with `shell` to go on."
    } else if now_ms >= watch.expires_at_ms {
        "it has expired. Set a new watch with `shell` to go on."
    } else if end_untold {
        "the command has ended, which is what it waits for. Its wake will tell you how it ended."
    } else {
        watch.ended = None;
        if let Some(wake) = watch.wake.as_mut() {
            wake.last = false;
        }
        // The old script's losses say nothing about the new one.
        watch.relaunches = 0;
        watch.running_since_ms = None;
        watch.resume_job = true;
        watch.start_again = true;
        return Ok(());
    };
    Err(format!("Watch `{id}` can't be restarted: {why}"))
}

/// Stops the job of a watch that was just told to start again. One that can't be stopped now is
/// stopped by the next scan.
pub(super) fn stop_old_job(jobs: &JobManager, watch: &JobMonitor) {
    let _ = end_job(jobs, &watch.job_id);
}

pub(super) fn stop_paused_job(jobs: &JobManager, monitor: &JobMonitor) -> Result<(), String> {
    if monitor.wake_on != WakeOn::Event {
        end_job(jobs, &monitor.job_id)?;
    }
    Ok(())
}

/// Moves a watch on once the turn of its wake has ended (any status but queued or running). One cut
/// off by a restart runs again, and so does a failed one with no chat to deliver to: a reminder
/// with a chat runs again on its own. The scan saves this; the board only looks ahead with it.
pub(crate) fn after_turn(task: &mut ScheduledTask, monitor: &mut JobMonitor, now_ms: u64) {
    if matches!(
        task.status.as_str(),
        TASK_WATCHING | TASK_PAUSED | "active" | "running" | "cancelled"
    ) {
        return;
    }
    let cut_off = task.status == "interrupted"
        || (task.status == "failed" && crate::heart::scheduler::reminder_target(task).is_none());
    if cut_off
        && let Some(wake) = monitor.wake.as_mut()
        && wake.attempts + 1 < MAX_WAKE_ATTEMPTS
    {
        wake.attempts += 1;
        task.status = "active".into();
        task.enabled = true;
        task.next_run_ms = Some(now_ms.saturating_add(60_000 * u64::from(wake.attempts)));
    } else if let Some(wake) = monitor.wake.take() {
        if wake.last {
            monitor.done = true;
        } else {
            task.status = TASK_WATCHING.into();
            task.enabled = true;
            task.next_run_ms = None;
        }
    }
}

/// Reads the job's new output, and notes how it ended once it has: stopping it at its expiry,
/// and starting it again when its process vanished or a restart of the machine ended it. Says whether its output has been read to
/// the end. A job whose status can't be read now is read again next scan.
fn follow_job(
    daemon: &Daemon,
    jobs: &JobManager,
    monitor: &mut JobMonitor,
    task: &ScheduledTask,
    now_ms: u64,
    groups: &JobGroups,
) -> bool {
    monitor.scan_failed = false;
    if monitor.wake_on == WakeOn::Event {
        if monitor.ended.is_some() {
            return true;
        }
        // An event from before the expiry may still be at the relay, as after sleep. This is read
        // before the log, which has every event up to then.
        let expired = now_ms >= monitor.expires_at_ms
            && heard_to_ms(daemon).is_none_or(|heard| heard >= monitor.expires_at_ms);
        let caught_up = read_events(
            &daemon.redactor(),
            daemon.bundle().root(),
            monitor,
            task,
            now_ms,
            MAX_MATCHED,
        );
        if !monitor.scan_failed {
            monitor.last_scan_ms = Some(now_ms);
        }
        if caught_up && expired {
            monitor.ended = Some(MonitorEnd {
                reason: "expired".into(),
                exit_code: None,
            });
        }
        return caught_up;
    }
    // The daemon may have stopped after saving the request but before stopping the job.
    if monitor.start_again && end_job(jobs, &monitor.job_id).is_err() {
        return false;
    }
    let job = match jobs.status(&monitor.job_id) {
        Ok(job) => Some(job),
        Err(ouro_hands::JobError::Unknown(_)) => None,
        Err(_) => {
            monitor.scan_failed = true;
            return false;
        }
    };
    let caught_up = match &job {
        Some(job) if monitor.wake_on == WakeOn::Line => {
            let running = job.status == JobStatus::Running;
            read_lines(
                &daemon.redactor(),
                monitor,
                job.log_path.as_ref(),
                running,
                now_ms,
                None,
                MAX_MATCHED,
            )
        }
        _ => true,
    };
    if monitor.ended.is_some() {
        if !monitor.scan_failed && job.is_some() {
            monitor.last_scan_ms = Some(now_ms);
        }
        return caught_up;
    }
    let process = job.as_ref().map(|j| groups.group(j));
    if process == Some(JobProcess::Frozen) {
        monitor.first_seen_stopped_ms.get_or_insert(now_ms);
    } else if matches!(
        process,
        Some(JobProcess::Running | JobProcess::Missing) | None
    ) {
        monitor.first_seen_stopped_ms = None;
    }
    // A successful exit or output check is still a check where group inspection is unavailable.
    // So is the one that finds the job over.
    if !monitor.scan_failed && !matches!(process, Some(JobProcess::Frozen) | None) {
        monitor.last_scan_ms = Some(now_ms);
    }
    let end = |reason: &str, exit_code| {
        Some(MonitorEnd {
            reason: reason.into(),
            exit_code,
        })
    };
    let restarted = job.as_ref().is_some_and(|j| jobs.ended_by_restart(j));
    // SIGKILL can take the command and leave the job's shell to write 137 down. A standing watch
    // with wakes left hasn't finished then. For any other, the code is the answer, so it's told.
    let killed = monitor.wake_on == WakeOn::Line
        && monitor.max_wakes > 1
        && monitor.wakes + u32::from(!monitor.matched.is_empty()) < monitor.max_wakes
        && now_ms < monitor.expires_at_ms
        && job.as_ref().and_then(|j| j.exit_code) == Some(128 + 9);
    if killed && !caught_up {
        return false; // the new job has a log of its own, so this one is read to its end first
    }
    let resume = monitor.resume_job;
    let unsaid = !(monitor.matched.is_empty() && monitor.repeats.is_empty());
    if resume && (!caught_up || (unsaid && now_ms < monitor.expires_at_ms)) {
        // Deliver buffered matches with their own job's tail. The last may finish the watch.
        return caught_up;
    }
    monitor.resume_job = false;
    let start_again = std::mem::take(&mut monitor.start_again);
    let running = job.as_ref().is_some_and(|j| j.status == JobStatus::Running);
    if running && monitor.relaunches > 0 {
        let since = *monitor.running_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(since) >= RAN_WELL_MS {
            monitor.relaunches = 0;
            monitor.running_since_ms = None;
        }
    }
    match job.as_ref().map(|j| (j.status, j.exit_code)) {
        Some((JobStatus::Running, _)) if now_ms >= monitor.expires_at_ms => {
            // One that couldn't be stopped is tried again next scan.
            if end_job(jobs, &monitor.job_id).is_ok() {
                monitor.ended = end("expired", None);
            }
        }
        Some((JobStatus::Running, _)) => {}
        Some((JobStatus::Exited, code)) if !(restarted || killed || start_again) => {
            monitor.ended = end("exited", code)
        }
        Some((JobStatus::Killed, _)) if !resume => monitor.ended = end("stopped", None),
        _ if resume && now_ms >= monitor.expires_at_ms => monitor.ended = end("expired", None),
        Some((JobStatus::Exited | JobStatus::Dead | JobStatus::Killed, _)) | None => {
            // The new job has a log of its own, so this one is read to its end first. If that
            // holds the watch's last wake, nothing is left to start the command for.
            let last = !monitor.matched.is_empty() && monitor.wakes + 1 >= monitor.max_wakes;
            if last || !caught_up {
                return caught_up;
            }
            let expired = now_ms >= monitor.expires_at_ms;
            if !expired && monitor.next_start_ms.is_some_and(|at| now_ms < at) {
                monitor.resume_job = resume;
                monitor.start_again = start_again;
                return caught_up;
            }
            let started = if !expired && (resume || monitor.relaunches < MAX_RELAUNCHES) {
                relaunch(daemon, monitor, task)
            } else {
                Err(NotStarted::ForGood)
            };
            if matches!(started, Err(NotStarted::Now(_))) {
                monitor.failed_starts += 1;
            }
            match started {
                Ok(job_id) => {
                    let event = if resume {
                        TelemetryEvent::new("scheduler", "monitor_resumed", Level::Info, now_ms)
                            .attr("previous_job_id", monitor.job_id.as_str())
                    } else {
                        TelemetryEvent::new("scheduler", "monitor_relaunched", Level::Warn, now_ms)
                            .attr("vanished_job_id", monitor.job_id.as_str())
                    };
                    daemon.telemetry_sink().emit(
                        event
                            .attr("task_id", task.id.as_str())
                            .attr("job_id", job_id.as_str()),
                    );
                    if let Some(job) = job.filter(|_| monitor.wake_on == WakeOn::Line) {
                        note_printed(&daemon.redactor(), monitor, job.log_path.as_ref());
                    }
                    monitor.job_id = job_id;
                    monitor.offset = 0;
                    monitor.last_scan_ms = None;
                    monitor.scan_failed = false;
                    if !resume {
                        monitor.relaunches += 1;
                    }
                    monitor.running_since_ms = None;
                    monitor.failed_starts = 0;
                    monitor.next_start_ms = None;
                }
                Err(NotStarted::Now(why)) if monitor.failed_starts < MAX_FAILED_STARTS => {
                    monitor.resume_job = resume;
                    monitor.start_again = start_again;
                    monitor.next_start_ms = Some(now_ms + START_AGAIN_MS);
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "monitor_not_started",
                            Level::Warn,
                            now_ms,
                        )
                        .attr("task_id", task.id.as_str())
                        .attr("tries", monitor.failed_starts)
                        .attr("error", why),
                    );
                }
                Err(_) if resume => monitor.ended = end("resume_failed", None),
                Err(_) if killed => monitor.ended = end("exited", Some(128 + 9)),
                Err(_) => monitor.ended = end("crashed", None),
            }
        }
    }
    caught_up
}

/// Why a command wasn't started again.
enum NotStarted {
    /// The policy won't have it, its tries are used up, or it expired.
    ForGood,
    /// It couldn't be started this time.
    Now(String),
}

/// Starts the monitor's command again as a background job through the `shell` tool, with the
/// task's trust, returning the new job's id.
fn relaunch(
    daemon: &Daemon,
    monitor: &JobMonitor,
    task: &ScheduledTask,
) -> Result<String, NotStarted> {
    let call = ToolCall {
        id: format!("monitor-relaunch-{}", random_hex(&OsRng, 4)),
        name: "shell".into(),
        input: json!({"command": monitor.command, "cwd": monitor.cwd, "background": true}),
    };
    let session = task
        .created_by_session
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("scheduled:{}", task.id));
    let trust = crate::heart::scheduler::resolve_task_trust(task);
    let now = |e: crate::DaemonError| NotStarted::Now(e.to_string());
    if daemon
        .clears_unattended(trust, &call)
        .map_err(now)?
        .is_err()
    {
        return Err(NotStarted::ForGood);
    }
    let said = daemon
        .run_tool_unattended(&session, trust, &call)
        .map_err(now)?
        .content;
    serde_json::from_str::<Value>(&said)
        .ok()
        .and_then(|body| Some(body.get("job_id")?.as_str()?.to_string()))
        .ok_or_else(|| NotStarted::Now(daemon.redactor().redact(&said)))
}

/// Notes the matching lines the ended job wrote to `log`, for telling them from news when the next
/// run prints them again. Those of the runs before it that it never got to stay noted.
fn note_printed(redactor: &SecretRedactor, monitor: &mut JobMonitor, log: &Path) {
    let mut offset = 0;
    let not_printed_again = std::mem::take(&mut monitor.to_repeat);
    while let Ok(read) = matching_lines(redactor, monitor, log, offset, false, None) {
        let hashes = read.lines.iter().map(|line| line_hash(line));
        monitor.to_repeat.extend(hashes);
        offset += read.bytes;
        if read.caught_up || monitor.to_repeat.len() >= MAX_TO_REPEAT {
            break;
        }
    }
    monitor.to_repeat.extend(not_printed_again);
    monitor.to_repeat.truncate(MAX_TO_REPEAT);
}

fn line_hash(line: &str) -> String {
    let mut hash = format!("{:x}", Sha256::digest(line));
    hash.truncate(16);
    hash
}

/// Reads the events log at bundle `root` on from where the monitor last stopped, and says whether
/// it read to the end. A log moved aside since is read to its end first.
fn read_events(
    redactor: &SecretRedactor,
    root: &Path,
    monitor: &mut JobMonitor,
    task: &ScheduledTask,
    now_ms: u64,
    keep: usize,
) -> bool {
    let log = ouro_arc::events_log_path(root);
    let set_ms = Some(task.created_at_ms.unwrap_or_default());
    let len = |path: &Path| std::fs::metadata(path).map_or(0, |m| m.len());
    if len(&log) < monitor.offset {
        let aside = log.with_extension("log.1");
        if len(&aside) >= monitor.offset {
            while !read_lines(redactor, monitor, &aside, true, now_ms, set_ms, keep) {}
        }
        monitor.offset = 0;
    }
    read_lines(redactor, monitor, &log, true, now_ms, set_ms, keep)
}

/// The matched lines no turn has had when their watch was cancelled.
#[derive(Default)]
pub(super) struct Unsent {
    pub(super) lines: Vec<String>,
    /// Those an earlier run of the command had printed too, so they may be old news.
    pub(super) repeats: Vec<String>,
}

/// A wake interrupted before any saved step still owns lines no turn has dealt with.
pub(super) fn wake_was_cut_off(arc: &ArcStore, task: &ScheduledTask) -> ouro_arc::Result<bool> {
    if task.status != "running" {
        return Ok(false);
    }
    let Some(due) = task.next_run_ms else {
        return Ok(true);
    };
    let key = crate::heart::copies::task_run(&task.id, due);
    let Some(turn) = arc.poll_turn_attempt(&key)? else {
        return Ok(true);
    };
    if turn.status == ouro_arc::TurnStatus::Completed || turn.fruitless < turn.attempts {
        return Ok(false);
    }
    if turn.status != ouro_arc::TurnStatus::Running {
        return Ok(true);
    }
    let payload = arc.find_payload(
        "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1",
        &[&key],
    )?;
    Ok(payload.is_none_or(|p| crate::hands::tools::child_registry::owner_stopped(&p["owner"])))
}

/// Ends the monitor of a task just cancelled here, whose record was `task` until then, and returns
/// the matched lines no turn has had, after a last read of its output. They stay in its record, so
/// a cancel asked for again gives them again. To be called under [`scanning`].
pub(super) fn end_cancelled(
    jobs: &JobManager,
    redactor: &SecretRedactor,
    root: Option<&Path>,
    task: &ScheduledTask,
    now_ms: u64,
) -> Unsent {
    let arc = jobs.store();
    let Ok(Some(rec)) = arc.get_record(KIND_JOB_MONITORS, &task.id) else {
        return Unsent::default();
    };
    let Ok(mut monitor) = serde_json::from_value::<JobMonitor>(rec.body) else {
        return Unsent::default();
    };
    if monitor.done {
        return Unsent {
            lines: monitor.matched,
            repeats: monitor.repeats,
        };
    }
    let stopped = stop_paused_job(jobs, &monitor).is_ok();
    let status = monitor
        .paused_from
        .as_ref()
        .map_or(task.status.as_str(), |p| p.status.as_str());
    let head = wake_head(&task.id, &monitor);
    let unread = match status {
        "active" | "failed" | "interrupted" => true,
        TASK_WATCHING => !shown_to_starter(arc, task, &head),
        _ => false,
    };
    if unread && let Some(mut wake) = monitor.wake.take() {
        wake.lines.append(&mut monitor.matched);
        monitor.matched = wake.lines;
        wake.repeats.append(&mut monitor.repeats);
        monitor.repeats = wake.repeats;
    }
    let keep = MAX_LAST_MATCHED;
    match monitor.wake_on {
        WakeOn::Line => {
            if let Ok(job) = jobs.status(&monitor.job_id) {
                let log = Path::new(&job.log_path);
                // A job that couldn't be stopped may write faster than it is read.
                let end = std::fs::metadata(log).map_or(0, |m| m.len());
                while !read_lines(redactor, &mut monitor, log, false, now_ms, None, keep)
                    && monitor.offset < end
                {}
            }
        }
        WakeOn::Event => {
            // As in [`resume`]: past its expiry, a paused watch's unread events may be too late.
            let too_late = monitor.paused_from.is_some() && now_ms >= monitor.expires_at_ms;
            if let Some(root) = root.filter(|_| monitor.ended.is_none() && !too_late) {
                while !read_events(redactor, root, &mut monitor, task, now_ms, keep) {}
            }
        }
        WakeOn::Exit => {}
    }
    keep_latest(&mut monitor.matched, MAX_LAST_BYTES);
    keep_latest(&mut monitor.repeats, MAX_LAST_BYTES);
    // A job that couldn't be stopped is tried again by the next scan.
    if stopped {
        monitor.done = true;
        monitor.paused_from = None;
        monitor.resume_job = false;
    }
    // The task is cancelled either way, and the next scan ends a monitor that wasn't saved.
    let _ = save(arc, &task.id, rec.generation, &monitor, None);
    Unsent {
        lines: monitor.matched,
        repeats: monitor.repeats,
    }
}

/// Keeps the latest of `lines` that are at most `max` bytes together, and of a latest one longer
/// than that, its start.
fn keep_latest(lines: &mut Vec<String>, max: usize) {
    let mut left = max;
    let fit = lines.iter().rev().take_while(|line| {
        let fits = line.len() <= left;
        left = left.saturating_sub(line.len());
        fits
    });
    let kept = fit.count().max(1);
    lines.drain(..lines.len().saturating_sub(kept));
    if let Some(line) = lines.first_mut().filter(|line| line.len() > max) {
        let cut = (0..=max).rev().find(|at| line.is_char_boundary(*at));
        line.truncate(cut.unwrap_or_default());
    }
}

/// Reads the whole lines written to `log` since the last scan (all of it once its writer is no
/// longer `running`), keeping each that matches the monitor's pattern, and says whether it read
/// to the end. The latest `keep` matches are kept. A log that can't be read counts as read; one cut
/// shorter (rotated) is read again from its start.
fn read_lines(
    redactor: &SecretRedactor,
    monitor: &mut JobMonitor,
    log: &std::path::Path,
    running: bool,
    now_ms: u64,
    event_monitor_set_ms: Option<u64>,
    keep: usize,
) -> bool {
    if std::fs::metadata(log).is_ok_and(|m| m.len() < monitor.offset) {
        monitor.offset = 0;
    }
    let from = monitor.offset;
    let read = match matching_lines(redactor, monitor, log, from, running, event_monitor_set_ms) {
        Ok(read) => read,
        Err(e) => {
            // The events log is created on the first delivery. Before then, absence is quiet.
            monitor.scan_failed |= !(event_monitor_set_ms.is_some()
                && e.kind() == std::io::ErrorKind::NotFound
                && monitor.last_event_seen_ms.is_none());
            return true;
        }
    };
    if event_monitor_set_ms.is_some() && read.any {
        monitor.last_event_seen_ms = Some(now_ms);
    }
    for line in read.lines {
        let hash = (!monitor.to_repeat.is_empty()).then(|| line_hash(&line));
        let printed_before = monitor
            .to_repeat
            .iter()
            .position(|h| Some(h) == hash.as_ref());
        if let Some(at) = printed_before {
            monitor.to_repeat.remove(at);
            monitor.repeats.push(line);
        } else {
            monitor.matched.push(line);
        }
        monitor.matched_since_ms.get_or_insert(now_ms);
    }
    for unsaid in [&mut monitor.matched, &mut monitor.repeats] {
        let over = unsaid.len().saturating_sub(keep);
        unsaid.drain(..over);
    }
    monitor.offset += read.bytes;
    read.caught_up
}

/// The matching lines of one read of a log.
struct LogRead {
    lines: Vec<String>,
    /// Whether it read any line, matching or not.
    any: bool,
    /// How far it read.
    bytes: u64,
    /// Whether that was to the end.
    caught_up: bool,
}

/// The lines in `log` from `offset` on that match the monitor's pattern, as [`read_lines`] reads
/// them.
fn matching_lines(
    redactor: &SecretRedactor,
    monitor: &JobMonitor,
    log: &Path,
    offset: u64,
    running: bool,
    event_monitor_set_ms: Option<u64>,
) -> std::io::Result<LogRead> {
    let buf = read_from(log, offset)?;
    let pattern = regex::Regex::new(monitor.pattern.as_deref().unwrap_or_default())
        .map_err(std::io::Error::other)?;
    let (whole, caught_up) = whole_lines(&buf, running);
    let mut lines = Vec::new();
    let mut any = false;
    for line in String::from_utf8_lossy(&buf[..whole]).lines() {
        any |= !line.is_empty();
        // An event the relay got before the monitor was set, or after it expired, is no news to
        // it, however late it reaches this machine. (A log line's time has whole seconds.)
        let (said, news) = match event_monitor_set_ms {
            Some(set_ms) => {
                let (said, late_from) = undated(line);
                (
                    said,
                    late_from.is_none_or(|at| {
                        (set_ms / 1000 * 1000..=monitor.expires_at_ms).contains(&at)
                    }),
                )
            }
            None => (line, true),
        };
        if news && pattern.is_match(said) {
            lines.push(redactor.redact(line.trim_end()));
        }
    }
    Ok(LogRead {
        lines,
        any,
        bytes: whole as u64,
        caught_up,
    })
}

/// How much of `buf` is whole lines (all of it once its writer is no longer `running`), and whether
/// it reaches the end of its file.
fn whole_lines(buf: &[u8], running: bool) -> (usize, bool) {
    let caught_up = (buf.len() as u64) < MAX_READ_BYTES;
    let whole = match buf.iter().rposition(|b| *b == b'\n') {
        _ if caught_up && !running => buf.len(),
        Some(at) => at + 1,
        None if buf.len() >= MAX_LINE_BYTES => buf.len(),
        None => 0,
    };
    (whole, caught_up)
}

/// What the next scans will find in a job's log.
#[derive(Default)]
struct Unread {
    /// A line that matches, printed more often than by earlier runs.
    news: bool,
    /// One that matches and is no news. Not looked for further once there is news.
    repeats: bool,
}

/// Looks ahead in the job's log as the next scans will read it. It changes nothing.
fn unread(monitor: &JobMonitor, job: &JobRecord) -> Unread {
    let mut found = Unread::default();
    let log: &Path = job.log_path.as_ref();
    let Ok(pattern) = regex::Regex::new(monitor.pattern.as_deref().unwrap_or_default()) else {
        return found;
    };
    let mut to_repeat = monitor.to_repeat.clone();
    // Lines are known by what the scan keeps of them. Only one with a value from the agent's vault,
    // which this redactor doesn't know, can be taken for news when it is none.
    let redactor = (!to_repeat.is_empty()).then(SecretRedactor::new);
    let mut at = monitor.offset;
    if std::fs::metadata(log).is_ok_and(|m| m.len() < at) {
        at = 0;
    }
    while let Ok(buf) = read_from(log, at) {
        let (whole, caught_up) = whole_lines(&buf, job.status == JobStatus::Running);
        let text = String::from_utf8_lossy(&buf[..whole]);
        for line in text.lines().filter(|line| pattern.is_match(line)) {
            let hash = redactor
                .as_ref()
                .map(|r| line_hash(&r.redact(line.trim_end())));
            let Some(known) = to_repeat.iter().position(|h| Some(h) == hash.as_ref()) else {
                found.news = true;
                return found;
            };
            to_repeat.remove(known);
            found.repeats = true;
        }
        if caught_up {
            break;
        }
        at += whole as u64;
    }
    found
}

/// Up to [`MAX_READ_BYTES`] of the file at `path` from `offset`.
fn read_from(path: &std::path::Path, offset: u64) -> std::io::Result<Vec<u8>> {
    let mut file = ouro_sandbox::open_plain(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(MAX_READ_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The wake the monitor owes now, if any, counting it. Matched lines wake once the debounce
/// has passed since the first (at once when the job has ended); otherwise the job's end wakes,
/// unless it was stopped by hand. Lines an earlier run had printed too wake the same way, but use
/// up none of the wakes asked for.
fn next_wake(monitor: &mut JobMonitor, now_ms: u64) -> Option<MonitorWake> {
    let settled = monitor
        .matched_since_ms
        .is_some_and(|since| now_ms >= since.saturating_add(monitor.debounce_ms));
    let ended = monitor.ended.clone();
    let due = settled || ended.is_some();
    let told_end = ended.as_ref().filter(|e| e.reason != "stopped");
    let reason = match told_end {
        _ if due && !monitor.matched.is_empty() => "matched".to_string(),
        Some(end) => end.reason.clone(),
        None if due && !monitor.repeats.is_empty() => "matched".to_string(),
        None => return None,
    };
    if monitor.matched.is_empty() && ended.is_none() {
        monitor.uncounted_wakes += 1;
    } else {
        monitor.wakes += 1;
    }
    monitor.matched_since_ms = None;
    Some(MonitorWake {
        reason,
        lines: std::mem::take(&mut monitor.matched),
        repeats: std::mem::take(&mut monitor.repeats),
        exit_code: ended.as_ref().and_then(|e| e.exit_code),
        tail: String::new(),
        last: ended.is_some() || monitor.wakes >= monitor.max_wakes,
        at_ms: now_ms,
        attempts: 0,
    })
}

/// Held while monitors are scanned or a wake is settled, so no two act on one monitor at once.
pub(super) fn scanning() -> MutexGuard<'static, ()> {
    static SCANNING: Mutex<()> = Mutex::new(());
    SCANNING.lock().unwrap_or_else(PoisonError::into_inner)
}

struct RunningTurn {
    began_ms: u64,
    /// The [`wake_head`] of each wake it has been shown.
    shown: HashSet<String>,
}

type RunningTurns = HashMap<(PathBuf, String), RunningTurn>;

/// The turns running in this process, by their bundle's database and session.
fn running_turns() -> MutexGuard<'static, RunningTurns> {
    static RUNNING: OnceLock<Mutex<RunningTurns>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn turn_key(arc: &ArcStore, session: &str) -> (PathBuf, String) {
    let db = std::fs::canonicalize(arc.path()).unwrap_or_else(|_| arc.path().to_path_buf());
    (db, session.to_string())
}

/// Whether the turn that started the monitor's job is still running, and so reads its wake itself.
/// A wake for a chat keeps its own turn, which runs again until it is delivered there.
fn starter_still_runs(arc: &ArcStore, monitor: &JobMonitor, task: &ScheduledTask) -> bool {
    monitor.wake_on != WakeOn::Event
        && task.target_sense.is_none()
        && task.created_by_session.as_deref().is_some_and(|session| {
            let began = running_turns()
                .get(&turn_key(arc, session))
                .map(|turn| turn.began_ms);
            began.is_some_and(|began| task.created_at_ms.is_some_and(|at| at >= began))
        })
}

/// Whether the turn that made `task` still runs and has been shown the wake that begins `head`.
fn shown_to_starter(arc: &ArcStore, task: &ScheduledTask, head: &str) -> bool {
    task.created_by_session.as_deref().is_some_and(|session| {
        let turns = running_turns();
        let turn = turns.get(&turn_key(arc, session));
        turn.is_some_and(|turn| turn.shown.contains(head))
    })
}

/// A running turn's hold on the wakes of the jobs it starts, until it is dropped.
pub(crate) struct OwnJobs<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    /// The wakes settled at a step so far, by monitor.
    told: RefCell<Vec<(String, MonitorWake)>>,
}

impl<'a> OwnJobs<'a> {
    pub(crate) fn of_turn(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        now_ms: u64,
    ) -> Self {
        let key = turn_key(arc, session);
        let turn = RunningTurn {
            began_ms: now_ms,
            shown: HashSet::new(),
        };
        running_turns().insert(key.clone(), turn);
        Self {
            arc,
            redactor,
            key,
            told: RefCell::default(),
        }
    }

    /// The wakes held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        let mut news = Vec::new();
        for (id, monitor, wake, task) in self.held() {
            let head = wake_head(&id, &monitor);
            if let Some(turn) = running_turns().get_mut(&self.key) {
                turn.shown.insert(head.clone());
            }
            match answered(history, &head) {
                None => {
                    let said = wake_lines(&monitor, &wake, &id);
                    let text = format!("{head}\n{said}{}", task.prompt.trim());
                    news.push(self.redactor.redact(&text));
                }
                // Its monitor watches on, so the next match needs the place this one holds.
                Some(true) if !wake.last => {
                    self.settle(&id, wake_number(&monitor));
                    self.told.borrow_mut().push((id, wake));
                }
                Some(_) => {}
            }
        }
        news
    }

    /// Ends the hold. When the turn `finished` its work, the wakes the model answered after are
    /// settled; any other gets a turn of its own from the next scan, and so do the lines settled
    /// at a step of a turn that didn't finish.
    pub(crate) fn end(self, history: &[Message], finished: bool) {
        for (id, wake) in self.told.take().into_iter().rev().filter(|_| !finished) {
            self.put_back(&id, wake);
        }
        for (id, monitor, _, _) in self.held() {
            if finished && answered(history, &wake_head(&id, &monitor)) == Some(true) {
                self.settle(&id, wake_number(&monitor));
            }
        }
    }

    /// The monitors holding a wake for this turn, by id.
    fn held(&self) -> Vec<(String, JobMonitor, MonitorWake, ScheduledTask)> {
        let monitors = self.arc.list(KIND_JOB_MONITORS).unwrap_or_default();
        let held = monitors.into_iter().filter_map(|rec| {
            let monitor: JobMonitor = serde_json::from_value(rec.body).ok()?;
            let wake = monitor.wake.clone()?;
            let task = self.arc.get_scheduled_task(&rec.id).ok()??.body;
            let mine = task.created_by_session.as_deref() == Some(self.key.1.as_str())
                && task.status == TASK_WATCHING
                && starter_still_runs(self.arc, &monitor, &task);
            mine.then_some((rec.id, monitor, wake, task))
        });
        held.collect()
    }

    /// Queues the lines of `wake` again, before any the monitor `id` has matched since.
    fn put_back(&self, id: &str, mut wake: MonitorWake) {
        let _scanning = scanning();
        let Ok(Some(rec)) = self.arc.get_record(KIND_JOB_MONITORS, id) else {
            return;
        };
        let Ok(mut monitor) = serde_json::from_value::<JobMonitor>(rec.body) else {
            return;
        };
        if !monitor.done {
            wake.lines.append(&mut monitor.matched);
            monitor.matched = wake.lines;
            wake.repeats.append(&mut monitor.repeats);
            monitor.repeats = wake.repeats;
            monitor.matched_since_ms.get_or_insert(0);
            let _ = save(self.arc, id, rec.generation, &monitor, None);
        }
    }

    /// Marks wake `number` of monitor `id` as told, unless a scan has moved it on.
    fn settle(&self, id: &str, number: u32) {
        let _scanning = scanning();
        let Ok(Some(rec)) = self.arc.get_record(KIND_JOB_MONITORS, id) else {
            return;
        };
        let Ok(Some(task)) = self.arc.get_scheduled_task(id) else {
            return;
        };
        let Ok(mut monitor) = serde_json::from_value::<JobMonitor>(rec.body) else {
            return;
        };
        if wake_number(&monitor) != number || task.body.status != TASK_WATCHING {
            return;
        }
        let Some(wake) = monitor.wake.clone() else {
            return;
        };
        let elsewhere = self.arc.elsewhere();
        let job = self.arc.get_job(&monitor.job_id).ok().flatten();
        let runs = job
            .is_some_and(|j| j.status == JobStatus::Running && !elsewhere(j.machine_id.as_deref()));
        // A job that couldn't be stopped keeps its last wake: the next scan stops it, telling nobody.
        if !(wake.last && runs) {
            monitor.wake = None;
        }
        let mut told = task.body;
        if wake.last {
            monitor.done = !runs;
            told.status = "completed".into();
            told.enabled = false;
        }
        let told = wake.last.then_some((task.generation, &told));
        // Unsaved, the wake gets a turn of its own: told twice rather than never.
        let _ = save(self.arc, id, rec.generation, &monitor, told);
    }
}

/// Which of all its wakes the monitor's current one is, counted or not.
fn wake_number(monitor: &JobMonitor) -> u32 {
    monitor.wakes + monitor.uncounted_wakes
}

/// How the news of a monitor's current wake begins, which is how the history is seen to hold it.
fn wake_head(id: &str, monitor: &JobMonitor) -> String {
    format!(
        "{NEWS_PREFIX} a job this turn started woke you (watch `{id}`, wake {}).",
        wake_number(monitor)
    )
}

/// Whether the model has answered since `history` showed the news beginning with `head`; `None`
/// when it doesn't show it.
fn answered(history: &[Message], head: &str) -> Option<bool> {
    let shows =
        |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(head));
    let mut rest = history
        .iter()
        .skip_while(|m| m.role != Role::User || !m.content.iter().any(shows));
    rest.next()?;
    Some(rest.any(|m| m.role == Role::Assistant))
}

impl Drop for OwnJobs<'_> {
    fn drop(&mut self) {
        running_turns().remove(&self.key);
    }
}

/// Keeps `monitor` (expected at `generation`) and, when given, its task (expected at its
/// generation) in one transaction.
pub(super) fn save(
    arc: &ArcStore,
    id: &str,
    generation: u64,
    monitor: &JobMonitor,
    task: Option<(u64, &ScheduledTask)>,
) -> ouro_arc::Result<()> {
    arc.transaction(|tx| {
        tx.cas_update(
            KIND_JOB_MONITORS,
            id,
            generation,
            &serde_json::to_value(monitor)?,
        )?;
        if let Some((task_generation, task)) = task {
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                id,
                task_generation,
                &serde_json::to_value(task)?,
            )?;
        }
        if monitor.done {
            tx.note_scheduled_end(id)?;
        }
        Ok(())
    })
}

/// The monitor kept for scheduled task `id`, if it has one.
pub(crate) fn of(arc: &ArcStore, id: &str) -> Option<JobMonitor> {
    let rec = arc.get_record(KIND_JOB_MONITORS, id).ok()??;
    serde_json::from_value(rec.body).ok()
}

/// Every monitor, by its task's id.
pub(crate) fn all(arc: &ArcStore) -> HashMap<String, JobMonitor> {
    let recs = arc.list(KIND_JOB_MONITORS).unwrap_or_default().into_iter();
    recs.filter_map(|r| Some((r.id, serde_json::from_value(r.body).ok()?)))
        .collect()
}

/// A machine that isn't known, but isn't this one.
pub(crate) const ANOTHER_MACHINE: &str = ouro_arc::UNKNOWN_MACHINE;

/// The other machine that keeps `task`'s monitor and runs its job, if one does. A monitor that
/// is over while its task still watches was copied from another's database: this machine never
/// leaves the two that way.
pub(crate) fn kept_by(
    arc: &ArcStore,
    task: &ScheduledTask,
    monitor: &JobMonitor,
) -> Option<String> {
    let elsewhere = arc.elsewhere();
    let theirs = |machine: Option<String>| machine.filter(|m| elsewhere(Some(m)));
    theirs(task.machine_id.clone()).or_else(|| {
        let job = arc.get_job(&monitor.job_id).ok().flatten();
        let copied = monitor.done && matches!(task.status.as_str(), TASK_WATCHING | TASK_PAUSED);
        theirs(job.and_then(|j| j.machine_id))
            .or_else(|| copied.then(|| ANOTHER_MACHINE.to_string()))
    })
}

/// The ids of those of `tasks` whose monitor this machine keeps and that aren't over.
pub(crate) fn kept_here(arc: &ArcStore, tasks: &[ScheduledTask]) -> Vec<String> {
    let live = tasks.iter().filter(|t| {
        t.status != "cancelled"
            && of(arc, &t.id).is_some_and(|m| !m.done && kept_by(arc, t, &m).is_none())
    });
    live.map(|t| t.id.clone()).collect()
}

/// Expiry stops waiting for a match, not work on a wake already fired or on what will fire one.
pub(crate) fn deadline(m: &JobMonitor, seen: Observation) -> Option<u64> {
    // Only the scan can rule out pre-expiry events still at the relay or unread in the log.
    let event_pending = m.wake_on == WakeOn::Event && m.ended.is_none();
    let will_wake = event_pending || untold_end(m) || seen.wakes_after_expiry(m);
    (!will_wake).then_some(m.expires_at_ms)
}

/// An end it hasn't told yet wakes the agent, unless a person stopped the job. Lines an earlier
/// run had printed are still told then, but an expiry only takes them along.
fn untold_end(m: &JobMonitor) -> bool {
    m.ended.as_ref().is_some_and(|e| match e.reason.as_str() {
        "stopped" => !m.repeats.is_empty(),
        reason => reason != "expired",
    })
}

pub(crate) fn live_on_board(
    task: &ScheduledTask,
    watch: Option<&JobMonitor>,
    paused: bool,
) -> bool {
    if !task.enabled
        || (paused && task.status != "running")
        || !matches!(task.status.as_str(), "active" | "running" | TASK_WATCHING)
    {
        return false;
    }
    let Some(m) = watch else {
        // A handed-off job watches while it waits for an answer or for a coding tool.
        return task.status != TASK_WATCHING || super::hand_off::is_of_one(&task.id);
    };
    if let Some(wake) = &m.wake {
        return wake.reason != "expired";
    }
    let will_wake = !m.matched.is_empty() || m.ended.is_none() || untold_end(m);
    will_wake && m.wakes < m.max_wakes
}

/// Only the prompt of a task that can still do the work can speak for a step.
pub(crate) fn assigned_steps(task: &ScheduledTask) -> impl Iterator<Item = &str> {
    let live = !crate::heart::scheduler::will_run_as_guest(task)
        && (task.status != "active" || task.next_run_ms.is_some());
    obligations::step_refs(&task.prompt).filter(move |_| live)
}

/// Exit always spends the final wake, even with a larger budget.
pub(crate) fn standing(monitor: &JobMonitor) -> bool {
    monitor.wake_on != WakeOn::Exit && monitor.max_wakes > 1
}

/// What a watch is for, as its machine tells the agent's other copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Watched {
    /// Empty from a build that doesn't say.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub observation: Observation,
    /// Its prompt, cut short.
    pub what: String,
    /// The desk cards it names. One that names none may still cover some.
    pub cards: Vec<String>,
    /// Never infer assignments from `what`: it is flattened and may be cut.
    /// Older copies report card activity only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    /// It can wake more than once.
    pub standing: bool,
    /// Kept there but doing no work now, so it covers nothing on the board. It is still told of,
    /// because a machine declared lost must name every watch it had.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    /// Missing while it has a wake to work on, which goes on past its expiry, and from a build
    /// that doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Its expiry, wake or not. Missing from a build that doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at_ms: Option<u64>,
    #[serde(default)]
    pub restart: Value,
}

impl Watched {
    /// The words its machine told that can name a card.
    pub(crate) fn words(&self) -> String {
        let input = &self.restart["input"];
        if input.is_null() {
            // Where it was cut short, what comes just before may be part of a longer name.
            let cut = self.what.strip_suffix(ouro_mind::now::CUT);
            let cut = cut.or_else(|| self.what.strip_suffix('…'));
            return cut.map_or_else(|| self.what.clone(), |start| format!("{start}-"));
        }
        ["title", "prompt", "command"]
            .map(|field| input[field].as_str().unwrap_or_default())
            .join("\n")
    }
}

/// The words of a task that can name a card or a session.
pub(crate) fn words(task: &ScheduledTask, monitor: Option<&JobMonitor>) -> String {
    let command = monitor.map_or("", |m| &m.command);
    let by = task.created_by_session.as_deref().unwrap_or_default();
    [&task.id, &task.title, &task.prompt, command, by].join("\n")
}

/// Instructions, never a call: the old working directory and the condition both
/// need checking on the replacement machine. Don't include log output or a PID.
pub(super) fn restart(task: &ScheduledTask, monitor: &JobMonitor) -> Value {
    let (tool, mut input) = if monitor.wake_on == WakeOn::Event {
        ("schedule_task", json!({"on_event": monitor.pattern}))
    } else {
        (
            "shell",
            json!({"command": monitor.command, "cwd": monitor.cwd,
            "wake_on": monitor.wake_on, "match": monitor.pattern}),
        )
    };
    input["title"] = json!(task.title);
    input["prompt"] = json!(task.prompt);
    input["target_sense"] = json!(task.target_sense);
    input["target_conversation_id"] = json!(task.target_conversation_id);
    input["max_wakes"] = json!(monitor.max_wakes);
    input["debounce_seconds"] = json!(monitor.debounce_ms / 1_000);
    if let Some(start) = task.created_at_ms {
        input["expires_in_minutes"] = json!(
            monitor
                .expires_at_ms
                .saturating_sub(start)
                .div_ceil(60_000)
                .max(1)
        );
    }
    if let Some(fields) = input.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    json!({"tool":tool, "input":input})
}

/// What each of `tasks` that is a watch this machine keeps is for.
pub(crate) fn watched(
    arc: &ArcStore,
    root: &Path,
    tasks: &[ScheduledTask],
    paused: bool,
    now_ms: u64,
) -> Vec<Watched> {
    let groups = JobGroups::default();
    let kept = kept_here(arc, tasks);
    let kept = tasks.iter().filter(|t| kept.contains(&t.id));
    let redactor = SecretRedactor::new();
    let desks = CardDesks::read(root);
    kept.filter_map(|t| {
        let mut monitor = of(arc, &t.id)?;
        let mut t = t.clone();
        after_turn(&mut t, &mut monitor, now_ms);
        let seen = Observation::here(arc, &groups, &t.id, &monitor, now_ms);
        let live = live_on_board(&t, Some(&monitor), paused);
        Some(Watched {
            id: t.id.clone(),
            observation: seen,
            what: ouro_mind::now::gist(&t.prompt),
            cards: desks
                .named(&words(&t, Some(&monitor)), [])
                .into_iter()
                .collect(),
            steps: assigned_steps(&t)
                .filter(|_| live)
                .map(str::to_owned)
                .collect(),
            held: !live,
            standing: standing(&monitor),
            paused: t.status == TASK_PAUSED,
            created_at_ms: t.created_at_ms,
            expires_at_ms: deadline(&monitor, seen),
            ends_at_ms: Some(monitor.expires_at_ms),
            restart: redactor.redact_value(&restart(&t, &monitor)),
        })
    })
    .map(|w| Watched {
        what: ouro_core::redact::hide_link_keys(&w.what),
        ..w
    })
    .collect()
}

/// What a woken task's prompt says about the wake.
pub(crate) fn wake_lines(monitor: &JobMonitor, wake: &MonitorWake, task_id: &str) -> String {
    if monitor.wake_on == WakeOn::Event {
        return event_lines(monitor, wake, task_id);
    }
    let why = match wake.reason.as_str() {
        "matched" => "a line matched".to_string(),
        "exited" => {
            let code = wake.exit_code.map(|c| format!(" with code {c}"));
            format!("it exited{}", code.unwrap_or_default())
        }
        "expired" => "it expired, so it was stopped before its condition held".to_string(),
        "resume_failed" => "its command couldn't be started again unattended; check the command and permissions before setting a new watch".into(),
        // `crashed`: a job stopped by hand never wakes.
        _ if monitor.failed_starts > 0 => format!(
            "its process vanished, and starting it again failed {} times in a row, a minute apart; \
             run it once with `shell` to see why",
            monitor.failed_starts
        ),
        _ => format!(
            "its process vanished and could not be started again after {} tries",
            monitor.relaunches
        ),
    };
    let mut text = String::new();
    // Its prompt was written for a match, so an end without one is said before anything else.
    if monitor.wake_on == WakeOn::Line && wake.reason != "matched" {
        let pattern = monitor.pattern.as_deref().unwrap_or_default();
        let since = if monitor.wakes > 1 {
            " since it last woke you"
        } else {
            ""
        };
        text.push_str(&format!(
            "No line matched `{pattern}`{since}, and the watch is over. Your prompt for this \
             watch was written for a match, so check whether it still applies.\n"
        ));
    }
    text.push_str(&format!(
        "Watch: background job `{}` running `{}` woke you: {why}.\n",
        monitor.job_id, monitor.command
    ));
    if !wake.lines.is_empty() {
        text.push_str(&format!("Matched lines:\n{}\n", wake.lines.join("\n")));
    }
    if !wake.repeats.is_empty() {
        text.push_str(&format!(
            "An earlier run of the command had already printed these, so they're maybe old news:\n{}\n",
            wake.repeats.join("\n")
        ));
        if wake.lines.is_empty() && !wake.last {
            text.push_str("This wake isn't counted.\n");
        }
    }
    if monitor.wake_on == WakeOn::Line && monitor.relaunches > 0 && wake.reason != "crashed" {
        text.push_str(&format!(
            "The command's process was lost, so it was started again from the top (so far, {} of at most {MAX_RELAUNCHES} times).\n",
            monitor.relaunches
        ));
    }
    if !wake.tail.trim().is_empty() {
        text.push_str(&format!("End of its output:\n{}\n", wake.tail.trim_end()));
    }
    text.push_str(&still_watching(
        monitor,
        wake,
        task_id,
        "The watch is finished and its job stopped.",
    ));
    if wake.last && wake.reason != "expired" && monitor.wakes < monitor.max_wakes {
        text.push_str(&format!(
            "That was with {} of {} wakes used. If you fix its script, call `tune_watch` with id \
             `{task_id}` and status `restart` in this turn and it watches on; don't set a new \
             watch.\n",
            monitor.wakes, monitor.max_wakes
        ));
    }
    text
}

/// What an event monitor's wake says: like a message from the sense that heard it.
fn event_lines(monitor: &JobMonitor, wake: &MonitorWake, task_id: &str) -> String {
    let pattern = monitor.pattern.as_deref().unwrap_or_default();
    let mut text = if wake.lines.is_empty() {
        format!(
            "Watch: no event matched `{pattern}` before it expired at {}.\n",
            format_iso8601_utc(monitor.expires_at_ms)
        )
    } else {
        format!(
            "Event (you watch for `{pattern}`):\n{}\n",
            wake.lines.join("\n")
        )
    };
    text.push_str(&still_watching(
        monitor,
        wake,
        task_id,
        "The watch is finished.",
    ));
    text
}

/// Whether the monitor watches on after this wake, and how to stop it if so.
fn still_watching(
    monitor: &JobMonitor,
    wake: &MonitorWake,
    task_id: &str,
    finished: &str,
) -> String {
    let mut text = String::new();
    if wake.last {
        text.push_str(finished);
        text.push('\n');
    } else {
        text.push_str(&format!(
            "It keeps watching: {} of {} wakes used, until {}.{} To pause it later, use \
             `tune_watch` with status `paused`. To stop it for good, call \
             `cancel_scheduled_task` with id `{task_id}`.\n",
            monitor.wakes,
            monitor.max_wakes,
            format_iso8601_utc(monitor.expires_at_ms),
            if monitor.wake_on == WakeOn::Event {
                ""
            } else {
                " If you change its script, load it from this turn with `tune_watch` and status \
                 `restart`; don't set a new watch."
            }
        ));
    }
    text
}
