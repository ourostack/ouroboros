//! Job monitors: a background job started with `shell`'s `wake_on`, watched here with no model
//! turn ([`scan`]). The scheduler scans every second, and when a monitor fires it ticks at once,
//! so the wake runs within about a second of the job exiting or printing a matching line.
//!
//! Each monitor wakes the agent through its one-shot scheduled task, kept in status
//! [`TASK_WATCHING`] until it fires: the scan makes the task `active` and due now, and the
//! scheduler runs it like any other, so a wake reaches its chat, waits while that chat is busy and
//! leaves a receipt. While the turn that started a job still runs, the wake is held for it
//! ([`OwnJobs`]): that turn reads it at its next step and no other turn starts. Answered wakes stay
//! settled even if a later step fails. Unanswered wakes wait for the job's retry, or reach one
//! watch turn together if the job won't retry. A match that lands while a wake is
//! queued or running is kept, and wakes the agent again once that turn ends, if wakes are left.
//! After its last wake (by default the first) the job's process group is stopped. A job still
//! running at its expiry is stopped, and the agent hears it expired. A job whose process vanished
//! without exiting (a reboot), or a standing watch whose command was killed outright (as macOS does
//! when memory runs out), is started again, up to [`MAX_RELAUNCHES`] times, and after that
//! the agent hears it crashed: the same command, which already passed the turn's hooks and
//! policy when it was first started, run again under the policy alone. When it can't be started
//! right now, it is tried again every [`START_AGAIN_MS`], up to [`MAX_FAILED_STARTS`] times. A job the agent or a
//! person killed through its job tools ends its monitor quietly. A wake whose turn failed, or was
//! cut off by a restart, runs again, up to [`MAX_WAKE_ATTEMPTS`] times. After that a task of its
//! own tells the agent what it was. While the daemon is paused, only the jobs of
//! cancelled or explicitly paused monitors are seen to.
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
use crate::hands::carry_on::{self, Behind};
use crate::proprioception::card_words::CardDesks;
use crate::senses::events::{heard_to_ms, undated};
use ouro_arc::{
    ArcStore, JobMonitor, JobRecord, JobStatus, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, LeftOut,
    MonitorEnd, MonitorWake, Record, ScheduledTask, TASK_PAUSED, TASK_WATCHING, WakeOn,
    WatchPosition, bundle_db_path, format_iso8601_utc,
};
use ouro_core::outside::mark;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, ContentBlock, Message, OsRng, Role, ToolCall, ToolContext, random_hex,
};
use ouro_hands::jobs::START_AS;
use ouro_hands::jobs::{JobGroups, JobProcess};
use ouro_hands::{JobError, JobManager};
use ouro_mind::now::NEWS_PREFIX;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
/// How long a look's watch waits for it.
/// 24 h: Claude 12-28, as long as a job's watch does by default; a look ends itself far sooner
const LOOK_EXPIRES: u64 = 24 * 60 * 60 * 1_000;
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
    /// The handed-off jobs a coding tool does.
    pub(crate) tools: Vec<(String, super::coding_tools::Run)>,
}

/// Reads every live monitor's job once and wakes the tasks whose condition holds.
pub fn scan(daemon: &Daemon, now_ms: u64) -> Scan {
    let scan = scan_all(daemon, now_ms).unwrap_or_else(|e| Scan {
        fired: Vec::new(),
        errors: vec![e.to_string()],
        tools: Vec::new(),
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
        let up_since_ms = *daemon.first_scan_ms.get_or_init(|| now_ms);
        let quiet = daemon.bundle().agent.scheduler.detached_turn_idle_minutes;
        let quiet_ms = quiet.saturating_mul(60_000);
        let (host, redactor) = (daemon.sense_host(), daemon.redactor());
        let times = (now_ms, up_since_ms, quiet_ms);
        super::hand_off::scan(arc, host.as_ref(), &redactor, times, &mut scan)?;
        let taken = |session: &str| daemon.is_session_taken(session);
        if let Err(e) = super::looks::scan(arc, taken, now_ms, &mut scan) {
            scan.errors.push(format!("slow looks: {e}"));
        }
        let tools = super::coding_tools::Tools {
            root: daemon.bundle().root().to_path_buf(),
            jobs: std::sync::Arc::clone(&state.jobs),
            redactor: daemon.redactor(),
        };
        let jobs = std::mem::take(&mut scan.tools);
        super::coding_tools::look(daemon, &tools, jobs, now_ms, quiet_ms);
    }
    Ok(scan)
}

#[derive(Default)]
struct Checks {
    groups: JobGroups,
    times: HashMap<String, u64>,
}

/// Ends a job, if it is one of this machine's. One that couldn't be ended is tried again.
pub(super) fn end_job(jobs: &JobManager, id: &str) -> Result<(), String> {
    match jobs.kill(id) {
        Ok(_) | Err(JobError::Unknown(_) | JobError::Elsewhere(..)) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// The id of the job watch `id` starts after `job_id`. It follows from what is already saved, so a
/// daemon that ended after starting the job and before saving its id finds the job again.
fn id_after(id: &str, job_id: &str) -> String {
    format!(
        "job-{:.12}",
        format!("{:x}", Sha256::digest(format!("{id}\0{job_id}")))
    )
}

/// The id of the watch's next job, and that job's status if it was already started.
fn next_job(
    jobs: &JobManager,
    id: &str,
    job_id: &str,
) -> Result<(String, Option<JobStatus>), JobError> {
    let next = id_after(id, job_id);
    match jobs.status(&next) {
        Ok(job) => Ok((next, Some(job.status))),
        Err(JobError::Unknown(_)) => Ok((next, None)),
        Err(e) => Err(e),
    }
}

/// Stops the watch's job, and any started after it whose id was never saved.
fn end_jobs(jobs: &JobManager, id: &str, monitor: &JobMonitor) -> Result<(), String> {
    let mut job = monitor.job_id.clone();
    loop {
        end_job(jobs, &job)?;
        job = id_after(id, &job);
        if jobs
            .store()
            .get_job(&job)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Ok(());
        }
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
        end_jobs(jobs, id, &monitor)?;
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
        return stop_paused_job(jobs, id, &monitor);
    }
    if task.status == "cancelled" {
        end_jobs(jobs, id, &monitor)?;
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
        // The turn of the last wake has ended (any status but queued or running). One cut off
        // by a restart runs again, and so does a failed one with no chat to deliver to: a
        // reminder with a chat runs again on its own.
        let cut_off = task.status == "interrupted"
            || (task.status == "failed"
                && crate::heart::scheduler::reminder_target(&task).is_none());
        let woke = !matches!(task.status.as_str(), TASK_WATCHING | "active" | "running");
        if woke
            && cut_off
            && let Some(wake) = monitor.wake.as_mut()
            && wake.attempts + 1 < MAX_WAKE_ATTEMPTS
        {
            wake.attempts += 1;
            task.status = "active".into();
            task.enabled = true;
            task.next_run_ms = Some(now_ms.saturating_add(60_000 * u64::from(wake.attempts)));
        } else if woke && let Some(wake) = monitor.wake.take() {
            use crate::heart::scheduler::{how_lost, tell_lost};
            if cut_off && let Some(how) = how_lost(arc, &task, wake.at_ms) {
                let found = found_lines(&monitor, &wake, id);
                tell_lost(daemon, arc, &task, wake.at_ms, &found, how)
                    .map_err(|e| e.to_string())?;
            }
            if wake.last {
                // Its job may not have been stopped when it woke.
                end_job(jobs, &monitor.job_id)?;
                monitor.done = true;
            } else {
                task.status = TASK_WATCHING.into();
                task.enabled = true;
                task.next_run_ms = None;
            }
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
            && !starter_will_retry(arc, &monitor, &task).map_err(|e| e.to_string())?
            && !batch_is_queued(arc, id, &monitor, &task).map_err(|e| e.to_string())?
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
    let control_epoch = watch
        .control_epoch
        .checked_add(1)
        .ok_or("The watch's pause/resume counter overflowed; check list_scheduled_tasks.")?;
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
        let unsaved = jobs
            .store()
            .get_job(&id_after(&task.id, &watch.job_id))
            .map_err(|e| e.to_string())?
            .is_some();
        match jobs.status(&watch.job_id) {
            Ok(job) if job.status == JobStatus::Killed => {
                return Err(format!(
                    "Watch `{}` was stopped. Set a new watch instead.",
                    task.id
                ));
            }
            // One waiting to be started again, or started again unsaved, hasn't finished: it still
            // is after the pause.
            Ok(job)
                if job.status == JobStatus::Exited
                    && watch.next_start_ms.is_none()
                    && !unsaved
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
    watch.control_epoch = control_epoch;
    Ok(())
}

pub(super) fn resume(
    jobs: &JobManager,
    task: &mut ScheduledTask,
    watch: &mut JobMonitor,
    now_ms: u64,
) -> Result<(), String> {
    let control_epoch = watch
        .control_epoch
        .checked_add(1)
        .ok_or("The watch's pause/resume counter overflowed; check list_scheduled_tasks.")?;
    let position = watch.paused_from.take().ok_or(
        "The watch's saved position is missing. Check list_scheduled_tasks before replacing it.",
    )?;
    task.status = position.status;
    task.next_run_ms = position.next_run_ms;
    task.enabled = matches!(task.status.as_str(), TASK_WATCHING | "active");
    watch.control_epoch = control_epoch;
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
///
/// A watch whose last wake has been told watches again: a handed-off job, or a turn that has taken
/// a step since, gets that wake only once it is settled, and is told that it can restart it.
pub(super) fn start_afresh(
    jobs: &JobManager,
    redactor: &SecretRedactor,
    id: &str,
    task: &mut ScheduledTask,
    watch: &mut JobMonitor,
    now_ms: u64,
) -> Result<(), String> {
    // The last one started since and never saved is the old copy.
    let mut unsaved = Vec::new();
    let mut next = id_after(id, &watch.job_id);
    while jobs
        .store()
        .get_job(&next)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        let after = id_after(id, &next);
        unsaved.push(std::mem::replace(&mut next, after));
    }
    let old = unsaved.last().unwrap_or(&watch.job_id);
    let told = has_told_its_last(task, watch);
    // A command that ended makes its wake the last, whatever wakes are left.
    let last = told || watch.wake.as_ref().is_some_and(|w| w.last);
    // `exit` waits for the end itself, so that is still told. For `line` it's no news any more.
    let end_untold = watch.wake_on == WakeOn::Exit
        && !last
        && match &watch.ended {
            Some(end) => end.reason != "stopped",
            None => jobs
                .status(old)
                .is_ok_and(|j| j.status == JobStatus::Exited && !jobs.ended_by_restart(&j)),
        };
    let why = if carry_on::behind(&watch.job_id, "").is_some() {
        "it waits for a slow call's answer and runs no command. Make that call again instead."
    } else if watch.wake_on == WakeOn::Event {
        "it waits for events and runs no command."
    } else if watch.copy_reason.is_some() {
        "its command belongs to a computer that stopped answering, so it can't run here. Check \
         what it waited for, then set a new watch with `shell`."
    } else if told && watch.wakes >= watch.max_wakes {
        "it has ended, with all its wakes used. Set a new watch with `shell` to go on."
    } else if last && watch.wakes >= watch.max_wakes {
        "this wake is its last, so the watch is ending. Set a new watch with `shell` to go on."
    } else if now_ms >= watch.expires_at_ms {
        "it has expired. Set a new watch with `shell` to go on."
    } else if end_untold {
        "the command has ended, which is what it waits for. Its wake will tell you how it ended."
    } else {
        watch.ended = None;
        if told {
            watch.done = false;
            watch.wake = None;
            task.status = TASK_WATCHING.into();
            task.enabled = true;
            task.next_run_ms = None;
        }
        if let Some(wake) = watch.wake.as_mut() {
            wake.last = false;
        }
        for job in unsaved {
            read_rest(jobs, redactor, watch, now_ms, MAX_MATCHED);
            read_next(jobs, redactor, watch, job);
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

/// Whether the watch of a command is over because its last wake has been told.
pub(super) fn has_told_its_last(task: &ScheduledTask, watch: &JobMonitor) -> bool {
    watch.wake_on != WakeOn::Event
        && matches!(task.status.as_str(), "completed" | "rested")
        && (watch.done || watch.wake.as_ref().is_some_and(|w| w.last))
}

/// Whether the turn of `ctx` is one that the wakes of watch `task`, now over, were for: one of the
/// session or the handed-off job that set it, or another such watch's turn, which reads them too.
/// Any other could open a job again that has finished and not told its result yet.
pub(super) fn was_set_for(arc: &ArcStore, task: &ScheduledTask, ctx: &ToolContext) -> bool {
    use super::hand_off::job_in;
    let Some(by) = task.created_by_session.as_deref() else {
        return false;
    };
    let here = ctx.starting_session();
    let reads_for_it = |id: &str| {
        let host = arc.get_scheduled_task(id).ok()??.body;
        own_session(&of(arc, id)?, &host)?;
        Some(same_batch(&host, task))
    };
    by == here
        || by == ctx.session_id
        || job_in(here).is_some_and(|id| job_in(by) == Some(id) || reads_for_it(id) == Some(true))
}

/// Stops the job of a watch that was just told to start again. One that can't be stopped now is
/// stopped by the next scan.
pub(super) fn stop_old_job(jobs: &JobManager, id: &str, watch: &JobMonitor) {
    let _ = end_jobs(jobs, id, watch);
}

pub(super) fn stop_paused_job(
    jobs: &JobManager,
    id: &str,
    monitor: &JobMonitor,
) -> Result<(), String> {
    if monitor.wake_on != WakeOn::Event {
        end_jobs(jobs, id, monitor)?;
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
/// and starting it again when its process vanished or a restart of the machine ended it. Says
/// whether its output has been read to the end. A job whose status can't be read now is read again
/// next scan.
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
    let session = task.created_by_session.as_deref().unwrap_or_default();
    if let Some(look) = carry_on::behind(&monitor.job_id, session) {
        monitor.resume_job = false;
        let reason = match look {
            Behind::Runs if now_ms < monitor.expires_at_ms => return true,
            Behind::Runs => "expired",
            Behind::AskAgain => "exited",
            Behind::Told => "stopped",
        };
        monitor.ended.get_or_insert_with(|| MonitorEnd {
            reason: reason.into(),
            exit_code: None,
        });
        return true;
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
    let running = job.as_ref().is_some_and(|j| j.status == JobStatus::Running);
    let next = if running {
        None
    } else {
        match next_job(jobs, &task.id, &monitor.job_id) {
            Ok(next) => Some(next),
            Err(_) => return false,
        }
    };
    let resume = monitor.resume_job;
    let unsaid = !(monitor.matched.is_empty() && monitor.repeats.is_empty());
    if resume && (!caught_up || (unsaid && now_ms < monitor.expires_at_ms)) {
        // Deliver buffered matches with their own job's tail. The last may finish the watch.
        return caught_up;
    }
    monitor.resume_job = false;
    let start_again = std::mem::take(&mut monitor.start_again);
    if let Some((next, Some(status))) = &next {
        // Started by a daemon that ended before saving so.
        if caught_up {
            follow_next(
                daemon,
                monitor,
                task,
                job.as_ref(),
                next.clone(),
                resume,
                now_ms,
            );
            if *status == JobStatus::Killed {
                // The pause or restart that stopped it still wants another, once this one is read.
                monitor.resume_job = resume;
                monitor.start_again = start_again;
            }
        }
        return caught_up;
    }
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
                relaunch(daemon, monitor, task, next.map(|(id, _)| id))
            } else {
                Err(NotStarted::ForGood)
            };
            if matches!(started, Err(NotStarted::Now(_))) {
                monitor.failed_starts += 1;
            }
            match started {
                Ok(job_id) => {
                    follow_next(daemon, monitor, task, job.as_ref(), job_id, resume, now_ms)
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

/// Watches `job_id`, the command started again after `job` ended.
fn follow_next(
    daemon: &Daemon,
    monitor: &mut JobMonitor,
    task: &ScheduledTask,
    job: Option<&JobRecord>,
    job_id: String,
    resume: bool,
    now_ms: u64,
) {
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
    monitor.first_seen_stopped_ms = None;
    if !resume {
        monitor.relaunches += 1;
    }
    monitor.running_since_ms = None;
    monitor.failed_starts = 0;
    monitor.next_start_ms = None;
}

/// Why a command wasn't started again.
enum NotStarted {
    /// The policy won't have it, its tries are used up, or it expired.
    ForGood,
    /// It couldn't be started this time.
    Now(String),
}

/// Starts the monitor's command again as a background job through the `shell` tool, with the
/// task's trust, returning the new job's id, which is the `planned` one.
fn relaunch(
    daemon: &Daemon,
    monitor: &JobMonitor,
    task: &ScheduledTask,
    planned: Option<String>,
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
        .run_tool_unattended(
            &session,
            trust,
            &call,
            planned.map(|id| format!("{START_AS}{id}")),
        )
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
    pub(super) left_out: LeftOut,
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
    if turn.status == ouro_arc::TurnStatus::Completed || turn.has_stepped {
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
            left_out: monitor.left_out,
        };
    }
    let stopped = stop_paused_job(jobs, &task.id, &monitor).is_ok();
    let status = monitor
        .paused_from
        .as_ref()
        .map_or(task.status.as_str(), |p| p.status.as_str());
    let head = wake_head(&task.id, &monitor);
    let unread = match status {
        "active" | "failed" | "interrupted" => true,
        TASK_WATCHING => !shown_to_turn(arc, &head),
        _ => false,
    };
    if unread && let Some(mut wake) = monitor.wake.take() {
        wake.lines.append(&mut monitor.matched);
        monitor.matched = wake.lines;
        wake.repeats.append(&mut monitor.repeats);
        monitor.repeats = wake.repeats;
        // Its jobs aren't carried over: the answer to a cancel names none.
        monitor.left_out.matched += wake.left_out.matched;
        monitor.left_out.repeats += wake.left_out.repeats;
    }
    let keep = MAX_LAST_MATCHED;
    match monitor.wake_on {
        WakeOn::Line => loop {
            read_rest(jobs, redactor, &mut monitor, now_ms, keep);
            let next = id_after(&task.id, &monitor.job_id);
            if !matches!(arc.get_job(&next), Ok(Some(_))) {
                break;
            }
            read_next(jobs, redactor, &mut monitor, next);
        },
        WakeOn::Event => {
            // As in [`resume`]: past its expiry, a paused watch's unread events may be too late.
            let too_late = monitor.paused_from.is_some() && now_ms >= monitor.expires_at_ms;
            if let Some(root) = root.filter(|_| monitor.ended.is_none() && !too_late) {
                while !read_events(redactor, root, &mut monitor, task, now_ms, keep) {}
            }
        }
        WakeOn::Exit => {}
    }
    monitor.left_out.matched += keep_latest(&mut monitor.matched, MAX_LAST_BYTES);
    monitor.left_out.repeats += keep_latest(&mut monitor.repeats, MAX_LAST_BYTES);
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
        left_out: monitor.left_out,
    }
}

/// Reads the output of a `line` watch's job up to where it is now.
fn read_rest(
    jobs: &JobManager,
    redactor: &SecretRedactor,
    monitor: &mut JobMonitor,
    now_ms: u64,
    keep: usize,
) {
    if monitor.wake_on != WakeOn::Line {
        return;
    }
    if let Ok(job) = jobs.status(&monitor.job_id) {
        let log = Path::new(&job.log_path);
        // A job that couldn't be stopped may write faster than it is read.
        let end = std::fs::metadata(log).map_or(0, |m| m.len());
        while !read_lines(redactor, monitor, log, false, now_ms, None, keep) && monitor.offset < end
        {
        }
    }
}

/// Goes on from a job read to its end to `next`, the one started after it.
fn read_next(jobs: &JobManager, redactor: &SecretRedactor, monitor: &mut JobMonitor, next: String) {
    if monitor.wake_on == WakeOn::Line
        && let Ok(job) = jobs.status(&monitor.job_id)
    {
        note_printed(redactor, monitor, Path::new(&job.log_path));
    }
    monitor.job_id = next;
    monitor.offset = 0;
}

/// Keeps the latest of `lines` that are at most `max` bytes together, and of a latest one longer
/// than that, its start, marked as cut. Returns how many it let go of.
fn keep_latest(lines: &mut Vec<String>, max: usize) -> usize {
    let mut left = max;
    let fit = lines.iter().rev().take_while(|line| {
        let fits = line.len() <= left;
        left = left.saturating_sub(line.len());
        fits
    });
    let kept = fit.count().max(1);
    let over = lines.len().saturating_sub(kept);
    // told: the caller counts them, and the wake or the cancel's answer says how many
    lines.drain(..over);
    if let Some(line) = lines.first_mut().filter(|line| line.len() > max) {
        let cut = (0..=max).rev().find(|at| line.is_char_boundary(*at));
        // told: the mark after it
        line.truncate(cut.unwrap_or_default());
        line.push(ouro_core::cut::MARK);
    }
    over
}

/// Reads the whole lines written to `log` since the last scan (all of it once its writer is no
/// longer `running`), keeping each that matches the monitor's pattern, and says whether it read
/// to the end. The latest `keep` matches are kept and those before them counted. A log that can't be
/// read counts as read; one cut shorter (rotated) is read again from its start.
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
        if monitor.copy_epoch > 0 && monitor.copy_seen.contains(&line_hash(&line)) {
            continue;
        }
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
    let left_out = &mut monitor.left_out;
    let before = left_out.total();
    for (unsaid, left_out) in [
        (&mut monitor.matched, &mut left_out.matched),
        (&mut monitor.repeats, &mut left_out.repeats),
    ] {
        let over = unsaid.len().saturating_sub(keep);
        // told: the count goes with the lines kept, and `earlier` says it
        unsaid.drain(..over);
        *left_out += over;
    }
    if left_out.total() > before && !left_out.jobs.contains(&monitor.job_id) {
        left_out.jobs.push(monitor.job_id.clone());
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
    for line in ouro_core::console::read_lossy(&buf[..whole]).lines() {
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
    unknown: bool,
}

/// Looks ahead in the job's log as the next scans will read it. It changes nothing.
fn unread(monitor: &JobMonitor, job: &JobRecord) -> Unread {
    let mut found = Unread::default();
    let log: &Path = job.log_path.as_ref();
    let Ok(pattern) = regex::Regex::new(monitor.pattern.as_deref().unwrap_or_default()) else {
        found.unknown = true;
        return found;
    };
    let mut to_repeat = monitor.to_repeat.clone();
    // Lines are known by what the scan keeps of them. Only one with a value from the agent's vault,
    // which this redactor doesn't know, can be taken for news when it is none.
    let redactor = (!to_repeat.is_empty()).then(SecretRedactor::new);
    let Ok(end) = std::fs::metadata(log).map(|m| m.len()) else {
        found.unknown = true;
        return found;
    };
    let at = if end < monitor.offset {
        0
    } else {
        monitor.offset
    };
    // The observer takes only the scanner's existing one-read budget. It never chases a writer.
    let Ok(buf) = read_from(log, at) else {
        found.unknown = true;
        return found;
    };
    let (whole, caught_up) = whole_lines(&buf, job.status == JobStatus::Running);
    found.unknown = !caught_up || at.saturating_add(whole as u64) < end;
    let text = ouro_core::console::read_lossy(&buf[..whole]);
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
    found
}

/// Up to [`MAX_READ_BYTES`] of the file at `path` from `offset`.
fn read_from(path: &std::path::Path, offset: u64) -> std::io::Result<Vec<u8>> {
    let mut file = ouro_sandbox::open_plain(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    // told: observations report unread output as unknown; scans continue at their saved offset
    file.take(MAX_READ_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The wake the monitor owes now, if any, counting it. Matched lines wake once the debounce
/// has passed since the first (at once when the job has ended); otherwise the job's end wakes,
/// unless it was stopped by hand. Lines an earlier run had printed too wake the same way, but use
/// up none of the wakes asked for.
pub(super) fn next_wake(monitor: &mut JobMonitor, now_ms: u64) -> Option<MonitorWake> {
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
    for line in &monitor.matched {
        let hash = line_hash(line);
        if !monitor.copy_seen.contains(&hash) {
            monitor.copy_seen.push(hash);
        }
    }
    Some(MonitorWake {
        reason,
        lines: std::mem::take(&mut monitor.matched),
        repeats: std::mem::take(&mut monitor.repeats),
        left_out: std::mem::take(&mut monitor.left_out),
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
    token: CancelToken,
    began_ms: u64,
    /// The [`wake_head`] of each wake it has been shown.
    shown: HashSet<String>,
}

type RunningTurns = HashMap<(PathBuf, String), Vec<RunningTurn>>;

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

/// The latest live turn that began before the job; a scheduled retry also owns its earlier jobs.
fn starter(arc: &ArcStore, monitor: &JobMonitor, task: &ScheduledTask) -> Option<CancelToken> {
    let session = own_session(monitor, task)?;
    let running = running_turns();
    running
        .get(&turn_key(arc, session))?
        .iter()
        .filter(|turn| {
            !turn.token.is_abandoned()
                && (session.starts_with("scheduled:")
                    || task.created_at_ms.is_some_and(|at| at >= turn.began_ms))
        })
        .max_by_key(|turn| turn.began_ms)
        .map(|turn| turn.token.clone())
}

/// Whether its starting turn still runs, or its scheduled session is being retried.
fn starter_still_runs(arc: &ArcStore, monitor: &JobMonitor, task: &ScheduledTask) -> bool {
    starter(arc, monitor, task).is_some()
}

fn own_session<'a>(monitor: &JobMonitor, task: &'a ScheduledTask) -> Option<&'a str> {
    (monitor.wake_on != WakeOn::Event && task.target_sense.is_none())
        .then_some(task.created_by_session.as_deref())
        .flatten()
}

fn starter_will_retry(
    arc: &ArcStore,
    monitor: &JobMonitor,
    task: &ScheduledTask,
) -> ouro_arc::Result<bool> {
    let Some(id) = own_session(monitor, task).and_then(|s| s.strip_prefix("scheduled:")) else {
        return Ok(false);
    };
    Ok(arc.get_scheduled_task(id)?.is_some_and(|rec| {
        rec.body.status == "running"
            || (rec.body.status == "active" && rec.body.enabled && rec.body.next_run_ms.is_some())
    }))
}

fn same_batch(a: &ScheduledTask, b: &ScheduledTask) -> bool {
    a.target_sense.is_none()
        && b.target_sense.is_none()
        && a.created_by_session.is_some()
        && a.created_by_session == b.created_by_session
        && a.trust == b.trust
        && a.machine_id == b.machine_id
}

/// The scan lock serializes choosing a host; its existing task claim survives a restart.
fn batch_is_queued(
    arc: &ArcStore,
    id: &str,
    monitor: &JobMonitor,
    task: &ScheduledTask,
) -> ouro_arc::Result<bool> {
    if own_session(monitor, task).is_none() {
        return Ok(false);
    }
    Ok(arc.list_scheduled_tasks()?.into_iter().any(|other| {
        other.id != id
            && same_batch(task, &other)
            && matches!(other.status.as_str(), "active" | "running")
            && of(arc, &other.id).is_some_and(|m| m.wake_on != WakeOn::Event && !m.done)
    }))
}

/// Whether the watch's wake is on its way to a turn, or a running turn has been shown it or will be.
pub(super) fn wake_is_out(arc: &ArcStore, monitor: &JobMonitor, task: &ScheduledTask) -> bool {
    let place = monitor.paused_from.as_ref();
    let status = place.map_or(&task.status, |p| &p.status);
    monitor.wake.is_some()
        && (matches!(status.as_str(), "active" | "running")
            || starter_still_runs(arc, monitor, task)
            || shown_to_turn(arc, &wake_head(&task.id, monitor)))
}

/// Whether a turn in this bundle still runs and has been shown the wake that begins `head`.
fn shown_to_turn(arc: &ArcStore, head: &str) -> bool {
    let db = turn_key(arc, "").0;
    running_turns().iter().any(|((turn_db, _), turns)| {
        turn_db == &db
            && turns
                .iter()
                .any(|turn| !turn.token.is_abandoned() && turn.shown.contains(head))
    })
}

/// Whether the turn that made `task` still runs and has been shown the wake that begins `head`.
/// A running turn's hold on the wakes of the jobs it starts, until it is dropped.
pub(crate) struct OwnJobs<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    turn: CancelToken,
    /// A fallback watch turn reads the other pending wakes of its starting session too.
    fallback: Option<ScheduledTask>,
}

impl<'a> OwnJobs<'a> {
    pub(crate) fn of_turn(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        turn: &CancelToken,
        now_ms: u64,
    ) -> Self {
        let key = turn_key(arc, session);
        let running = RunningTurn {
            token: turn.clone(),
            began_ms: now_ms,
            shown: HashSet::new(),
        };
        running_turns()
            .entry(key.clone())
            .or_default()
            .push(running);
        let fallback = session.strip_prefix("scheduled:").and_then(|id| {
            let monitor = of(arc, id)?;
            let task = arc.get_scheduled_task(id).ok()??.body;
            own_session(&monitor, &task)?;
            Some(task)
        });
        Self {
            arc,
            redactor,
            key,
            turn: turn.clone(),
            fallback,
        }
    }

    /// The wakes held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        let mut news = Vec::new();
        for (id, monitor, wake, task) in self.held() {
            let head = wake_head(&id, &monitor);
            if let Some(turn) = running_turns().get_mut(&self.key).and_then(|turns| {
                turns
                    .iter_mut()
                    .find(|turn| turn.token.shares_mailbox(&self.turn))
            }) {
                turn.shown.insert(head.clone());
            }
            match answered(history, &head) {
                None => {
                    let said = wake_lines(&monitor, &wake, &id);
                    let text = format!("{head}\n{said}{}", task.prompt.trim());
                    news.push(self.redactor.redact(&text));
                }
                Some(true) => {
                    self.settle(&id, wake_number(&monitor));
                }
                Some(_) => {}
            }
        }
        news
    }

    /// An answer settles its news, not the whole job. Unanswered wakes remain for retry or fallback.
    pub(crate) fn end(self, history: &[Message]) {
        for (id, monitor, _, _) in self.held() {
            if answered(history, &wake_head(&id, &monitor)) == Some(true) {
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
            let mine = own_session(&monitor, &task).is_some()
                && task.status == TASK_WATCHING
                && ((task.created_by_session.as_deref() == Some(self.key.1.as_str())
                    && starter(self.arc, &monitor, &task)
                        .is_some_and(|turn| turn.shares_mailbox(&self.turn)))
                    || self.fallback.as_ref().is_some_and(|host| {
                        same_batch(host, &task)
                            && running_turns().get(&self.key).is_some_and(|turns| {
                                turns
                                    .iter()
                                    .rev()
                                    .find(|turn| !turn.token.is_abandoned())
                                    .is_some_and(|turn| turn.token.shares_mailbox(&self.turn))
                            })
                    }));
            mine.then_some((rec.id, monitor, wake, task))
        });
        held.collect()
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
        let mut running = running_turns();
        if let Some(turns) = running.get_mut(&self.key) {
            turns.retain(|turn| !turn.token.shares_mailbox(&self.turn));
            if turns.is_empty() {
                running.remove(&self.key);
            }
        }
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
    /// It can wake more than once. Read only by copies on v2-2.0.1003 or older, which can't read a
    /// note without it.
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

/// Has the session of `ctx` told, as of a job of its own, when the look `job` of
/// [`carry_on`] ends, unless a watch it still has tells it. `what` is what it looks for, and
/// `again` the call that gets the answer.
pub(crate) fn watch_look(
    arc: &ArcStore,
    ctx: &ToolContext,
    job: &str,
    what: &str,
    again: &ToolCall,
    now_ms: u64,
) -> Result<(), String> {
    // Two of a turn's calls can ask at once.
    static SAVES: Mutex<()> = Mutex::new(());
    let _one = SAVES.lock().unwrap_or_else(PoisonError::into_inner);
    let tells = |id: &str| {
        let task = arc.get_record(KIND_SCHEDULED_TASKS, id).ok().flatten();
        task.is_some_and(|t| {
            t.body["status"] == TASK_WATCHING
                && t.body["created_by_session"] == ctx.session_id.as_str()
        })
    };
    if (all(arc).iter()).any(|(id, m)| m.job_id == job && !m.done && tells(id)) {
        return Ok(());
    }
    let id = format!("watch-{now_ms}-{}", random_hex(&OsRng, 4));
    let task = ScheduledTask {
        id: id.clone(),
        title: format!("Get the answer: {what}"),
        prompt: format!(
            "`{0}` ({what}) has finished. Unless you already have its answer, call `{0}` once more \
             with exactly this input: {1}. It answers at once, unless Ouro restarted since; then it \
             starts again. Then see in session `{2}` (`peek_session`) what it was for and whether \
             that is done by now. If it isn't, finish it and answer whoever waits there.",
            again.name,
            again.input,
            ctx.starting_session()
        ),
        schedule: "when it has finished".into(),
        next_run_ms: None,
        last_run_ms: None,
        enabled: true,
        one_shot: true,
        target_sense: None,
        target_conversation_id: None,
        created_by_session: Some(ctx.session_id.clone()),
        status: TASK_WATCHING.into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(now_ms),
        trust: Some(ctx.trust.as_str().into()),
        machine_id: arc.machine(),
        peer_warnings: None,
        cut_off_sessions: Vec::new(),
    };
    let monitor = JobMonitor {
        job_id: job.into(),
        command: again.name.clone(),
        cwd: String::new(),
        portable: false,
        copy_epoch: 0,
        control_epoch: 0,
        settings_epoch: 0,
        copy_seen: Vec::new(),
        copy_reason: None,
        start_again: false,
        wake_on: WakeOn::Exit,
        pattern: None,
        expires_at_ms: now_ms.saturating_add(LOOK_EXPIRES),
        max_wakes: 1,
        debounce_ms: 0,
        wakes: 0,
        uncounted_wakes: 0,
        offset: 0,
        matched: Vec::new(),
        repeats: Vec::new(),
        left_out: Default::default(),
        to_repeat: Vec::new(),
        matched_since_ms: None,
        ended: None,
        relaunches: 0,
        failed_starts: 0,
        next_start_ms: None,
        wake: None,
        paused_from: None,
        resume_job: false,
        done: false,
        running_since_ms: None,
        last_scan_ms: None,
        first_seen_stopped_ms: None,
        last_event_seen_ms: None,
        scan_failed: false,
    };
    carry_on::wakes(job, format!("scheduled:{id}"));
    let keep = || {
        let source = arc.tool_source(ctx, now_ms);
        let (task, monitor) = (
            serde_json::to_value(&task)?,
            serde_json::to_value(&monitor)?,
        );
        arc.transaction(|tx| {
            tx.put_record_from(KIND_SCHEDULED_TASKS, &id, &task, &source)?;
            tx.put_record_from(KIND_JOB_MONITORS, &id, &monitor, &source)?;
            Ok(())
        })
    };
    keep().map_err(|e: ouro_arc::ArcError| e.to_string())
}

/// What a woken task's prompt says about the wake.
pub(crate) fn wake_lines(monitor: &JobMonitor, wake: &MonitorWake, task_id: &str) -> String {
    if carry_on::behind(&monitor.job_id, "").is_some() {
        return match wake.reason.as_str() {
            "expired" => "It still ran after a day, so this watch gave up on it.\n".into(),
            _ => String::new(),
        };
    }
    if monitor.wake_on == WakeOn::Event {
        return event_lines(monitor, wake, task_id);
    }
    let why = match wake.reason.as_str() {
        "cannot_move" => monitor.copy_reason.clone().unwrap_or_else(|| "its computer stopped answering; the command was not declared portable, so it was not run again. Check the original condition before setting a new watch".into()),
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
    if wake.reason != "cannot_move"
        && let Some(reason) = &monitor.copy_reason
    {
        text.push_str(&format!("This watch will not continue here: {reason}.\n"));
    }
    if !wake.lines.is_empty() {
        let lines = mark("a background command's output", &wake.lines.join("\n"));
        text.push_str(&format!("Matched lines:\n{lines}\n"));
        text.push_str(&earlier(monitor, wake, wake.left_out.matched));
    }
    if !wake.repeats.is_empty() {
        let lines = mark("a background command's output", &wake.repeats.join("\n"));
        text.push_str(&format!(
            "An earlier run of the command had already printed these, so they're maybe old news:\n{lines}\n"
        ));
        text.push_str(&earlier(monitor, wake, wake.left_out.repeats));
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
        let tail = mark("a background command's output", wake.tail.trim_end());
        text.push_str(&format!("End of its output:\n{tail}\n"));
    }
    text.push_str(&still_watching(
        monitor,
        wake,
        task_id,
        "The watch is finished and its job stopped.",
    ));
    if wake.last
        && monitor.copy_reason.is_none()
        && wake.at_ms < monitor.expires_at_ms
        && monitor.wakes < monitor.max_wakes
    {
        text.push_str(&format!(
            "That was with {} of {} wakes used. If you fix its script, call `tune_watch` with id \
             `{task_id}` and status `restart` before {} and it watches on; don't set a new \
             watch.\n",
            monitor.wakes,
            monitor.max_wakes,
            format_iso8601_utc(monitor.expires_at_ms)
        ));
    }
    text
}

/// [`wake_lines`] for a wake whose own turn was lost: its watch can't be restarted then.
pub(crate) fn found_lines(monitor: &JobMonitor, wake: &MonitorWake, task_id: &str) -> String {
    let mut monitor = monitor.clone();
    if wake.last {
        monitor.max_wakes = monitor.wakes;
    }
    wake_lines(&monitor, wake, task_id)
}

/// Says that `n` more lines matched before those a wake shows, and where they may still be.
fn earlier(monitor: &JobMonitor, wake: &MonitorWake, n: usize) -> String {
    let lines = match n {
        0 => return String::new(),
        1 => "1 more line matched".to_string(),
        n => format!("{n} more lines matched"),
    };
    let find = if monitor.wake_on == WakeOn::Event {
        "Look at where the events come from for what you missed.".to_string()
    } else {
        format!(
            "`job_status` with job_id `{}` shows the end of that job's output, and names the file \
             with all of it except to guests.",
            wake.left_out.jobs.join("` or `")
        )
    };
    format!("{lines} before these and can't be shown here. {find}\n")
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
            "Event (you watch for `{pattern}`):\n{}\n{}",
            mark("the events log", &wake.lines.join("\n")),
            earlier(monitor, wake, wake.left_out.matched)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod turn_tests {
    use super::*;

    /// A store in which `chat` started a watched job at 20, whose wake waits to be told.
    fn job_with_news() -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let mut task = arc.wake_task(
            "watch".into(),
            "Watch".into(),
            "Report the result.".into(),
            "family",
            20,
        );
        task.status = TASK_WATCHING.into();
        task.created_by_session = Some("chat".into());
        task.created_at_ms = Some(20);
        let task = serde_json::to_value(task).unwrap();
        arc.put_record(KIND_SCHEDULED_TASKS, "watch", &task)
            .unwrap();
        let monitor = json!({
            "job_id": "job-1", "command": "true", "cwd": "/", "wake_on": "exit",
            "expires_at_ms": 1_000_000, "max_wakes": 1, "wakes": 1,
            "wake": {"reason": "exited", "exit_code": 0, "last": true, "at_ms": 30},
        });
        arc.put_record(KIND_JOB_MONITORS, "watch", &monitor)
            .unwrap();
        (dir, arc)
    }

    fn waits_for_its_turn(arc: &ArcStore) -> bool {
        let task = arc.get_scheduled_task("watch").unwrap().unwrap().body;
        starter_still_runs(arc, &of(arc, "watch").unwrap(), &task)
    }

    #[test]
    fn an_older_turn_ending_leaves_the_newer_one_its_jobs_news() {
        let (_dir, arc) = job_with_news();
        let redactor = SecretRedactor::new();
        let older = OwnJobs::of_turn(&arc, &redactor, "chat", &CancelToken::new(), 5);
        let newer = OwnJobs::of_turn(&arc, &redactor, "chat", &CancelToken::new(), 10);
        assert_eq!(
            running_turns().get(&turn_key(&arc, "chat")).unwrap().len(),
            2
        );
        assert!(newer.news(&[]).concat().contains("Report the result."));
        drop(older);
        assert_eq!(
            running_turns().get(&turn_key(&arc, "chat")).unwrap().len(),
            1
        );
        assert!(waits_for_its_turn(&arc));
        let monitor = of(&arc, "watch").unwrap();
        assert!(shown_to_turn(&arc, &wake_head("watch", &monitor)));
        assert!(newer.news(&[]).concat().contains("Report the result."));
        drop(newer);
        assert!(!waits_for_its_turn(&arc));
        assert!(!running_turns().contains_key(&turn_key(&arc, "chat")));
    }

    #[test]
    fn a_turn_left_behind_for_dead_holds_none_of_its_jobs_news() {
        let (_dir, arc) = job_with_news();
        let redactor = SecretRedactor::new();
        let stuck = CancelToken::new();
        let older = OwnJobs::of_turn(&arc, &redactor, "chat", &stuck, 10);
        assert!(waits_for_its_turn(&arc));
        assert!(!older.news(&[]).is_empty());
        let monitor = of(&arc, "watch").unwrap();
        let task = arc.get_scheduled_task("watch").unwrap().unwrap().body;
        assert!(wake_is_out(&arc, &monitor, &task));
        stuck.abandon();
        assert!(!waits_for_its_turn(&arc));
        assert!(!shown_to_turn(&arc, &wake_head("watch", &monitor)));
        assert!(!wake_is_out(&arc, &monitor, &task));
        // The job began before this one did, so its wake gets a turn of its own.
        let newer = OwnJobs::of_turn(&arc, &redactor, "chat", &CancelToken::new(), 25);
        assert!(!waits_for_its_turn(&arc));
        assert!(older.news(&[]).is_empty() && newer.news(&[]).is_empty());
    }

    #[test]
    fn only_the_latest_eligible_turn_reads_the_news_even_when_start_times_match() {
        let (_dir, arc) = job_with_news();
        let redactor = SecretRedactor::new();
        let older = OwnJobs::of_turn(&arc, &redactor, "chat", &CancelToken::new(), 10);
        let newer = OwnJobs::of_turn(&arc, &redactor, "chat", &CancelToken::new(), 10);
        assert!(older.news(&[]).is_empty());
        assert_eq!(newer.news(&[]).len(), 1);
    }

    #[test]
    fn scheduled_retries_keep_earlier_jobs_without_an_abandoned_turn_holding_them() {
        let (_dir, arc) = job_with_news();
        let redactor = SecretRedactor::new();
        let record = arc.get_scheduled_task("watch").unwrap().unwrap();
        let mut task = record.body;
        task.created_by_session = Some("scheduled:work".into());
        arc.cas_update(
            KIND_SCHEDULED_TASKS,
            "watch",
            record.generation,
            &serde_json::to_value(task).unwrap(),
        )
        .unwrap();
        let older = OwnJobs::of_turn(&arc, &redactor, "scheduled:work", &CancelToken::new(), 25);
        let cancel = CancelToken::new();
        let newer = OwnJobs::of_turn(&arc, &redactor, "scheduled:work", &cancel, 30);
        assert!(older.news(&[]).is_empty());
        drop(older);
        assert!(waits_for_its_turn(&arc));
        assert_eq!(newer.news(&[]).len(), 1);
        cancel.abandon();
        assert!(!waits_for_its_turn(&arc));
        assert!(newer.news(&[]).is_empty());
    }

    #[test]
    fn a_late_or_abandoned_fallback_turn_cannot_hold_the_newer_turns_shown_news() {
        let (_dir, arc) = job_with_news();
        let redactor = SecretRedactor::new();
        let older = OwnJobs::of_turn(&arc, &redactor, "scheduled:watch", &CancelToken::new(), 25);
        let cancel = CancelToken::new();
        let newer = OwnJobs::of_turn(&arc, &redactor, "scheduled:watch", &cancel, 30);
        assert!(older.news(&[]).is_empty());
        assert_eq!(newer.news(&[]).len(), 1);
        drop(older);
        let monitor = of(&arc, "watch").unwrap();
        let task = arc.get_scheduled_task("watch").unwrap().unwrap().body;
        assert!(wake_is_out(&arc, &monitor, &task));
        cancel.abandon();
        assert!(newer.news(&[]).is_empty());
        assert!(!wake_is_out(&arc, &monitor, &task));
    }
}
