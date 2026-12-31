//! Crash-safe background habit and scheduled-task scheduler for `ouro-daemon`.
//!
//! Runs automatically inside `ouro-daemon` (`ControlServer::start` / `ouro-v2 up`) on a
//! configurable tick interval (default 30s) with clean condvar-backed shutdown on `stop`/`Drop`,
//! and exposes a deterministic synchronous [`BackgroundScheduler::tick`] method for `ManualClock`
//! tests without sleeping.
//!
//! Enforces every safety invariant before firing a turn:
//! 1. Non-LLM `paused` control flag (`control_flags` `"paused"`) skips cleanly while paused.
//! 2. No daily count of turns limits what runs: a habit's cadence and a task's schedule set its
//!    pace.
//! 3. A run waits only for its own session (`scheduled:<id>`, `habit:<id>`), never for the chat
//!    that made it or the one it writes to: a send there reaches a turn already running. In the
//!    background each task and habit gets a thread of its own, so no other due work waits for
//!    its turn to end.
//!
//! Each tick first picks up edits to the bundle, as a turn does when it starts, so the scheduler
//! never runs on a stale copy when no chat turn came between. A habit paused or edited in
//! `habits/<id>.md` is synced before anything is chosen to run, and a habit whose file was
//! removed, or no longer defines a habit, is retired from `ouro.db` and logs
//! `daemon.habit_retired`. A habit saved any other way is left alone.

use crate::Delivered;
use crate::LaneExecutorRegistry;
use crate::control_api::EventBus;
use crate::credentials::CredentialWait;
use crate::heart::copies::turn_of;
use crate::heart::hand_off::{self, InTurn, Went};
use crate::heart::monitors::OwnJobs;
use crate::heart::schedule_tools::{HabitRunOutcome, HabitRunner};
use crate::recent_exchange::recent_exchange_elsewhere;
use crate::{
    Daemon, DaemonError, Result, SYNTHETIC_PROVIDER, SessionMediaExecutor, SyntheticModel,
    TurnReport, TurnRequest, append_volatile_block, format_trust, format_utc_iso8601,
    load_session_history_authoritative, persist_session_history_cas, sanitize,
};
use ouro_arc::{
    ArcStore, ClaimedScheduledTask, DebouncedSnapshotExporter, HabitInput, HabitReceipt,
    KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_SCHEDULED_TASKS, Record, ReminderRelay, ScheduleExpr,
    ScheduledTask, TurnStatus, bundle_db_path, extract_habit_status, format_iso8601_utc,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::PolicyEngine;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{
    TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, run_turn_observed,
};
use ouro_core::{
    CancelToken, Clock, Message, ModelExecutor, OsRng, SystemBlock, ToolExecutor, Trust, random_hex,
};
use ouro_mind::{Diagnostic, LaneName, RepairActor, Severity};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, TryLockError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(30);
/// How often the scheduler thread reads job monitors between ticks.
const MONITOR_SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// When this process's scheduler thread last went round, by the daemon's clock; 0 before it runs.
static TICKED_MS: AtomicU64 = AtomicU64::new(0);

/// How long ago the scheduler last went round, for `/v1/health`; `None` when none runs here.
pub fn ticked_ms_ago(now_ms: u64) -> Option<u64> {
    let at = TICKED_MS.load(Ordering::Relaxed);
    (at > 0).then(|| now_ms.saturating_sub(at))
}
const DEFAULT_MAX_RUNS_PER_TICK: usize = 8;
/// How long after the host took up a person's turn new background turns still wait for it to get
/// ready. Turns on one very busy Mac took 38 s at the median and 101 s at most, 30 December 2026.
const PERSON_FIRST_MS: u64 = 2 * 60 * 1000;
/// A background turn this late starts all the same, so a day full of chats never stops them.
const LATE_ENOUGH_MS: u64 = 5 * 60 * 1000;
const MAX_SUMMARY_CHARS: usize = 1_000;
/// Runs a reminder with a delivery target gets before it is reported as undelivered.
pub const MAX_REMINDER_ATTEMPTS: u32 = 3;
/// How long an undelivered reminder waits before its second and third runs.
const REMINDER_RETRY_BACKOFF_MS: [u64; 2] = [60_000, 300_000];

/// How a run ended when no model on its lane could answer ([`ouro_core::ModelError::fails_over`]).
const NO_MODEL: &str = "no_model";

/// Configuration for [`BackgroundScheduler`].
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Wall-clock interval between background ticks (default 30s).
    pub tick_interval: Duration,
    /// Maximum due habits run, and due tasks started, in a single tick so shutdown remains
    /// responsive. It never limits how many tasks' turns are going at once: those past it start
    /// on the next tick, even while the earlier ones still run.
    pub max_runs_per_tick: usize,
    /// Whether to run an initial tick immediately when the background thread starts.
    pub run_on_start: bool,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval: DEFAULT_SCHEDULER_TICK,
            max_runs_per_tick: DEFAULT_MAX_RUNS_PER_TICK,
            run_on_start: true,
        }
    }
}

/// The key of the turn `session` runs for the occurrence due at `due_ms`: the key of the one a
/// restart cut off when there is one, so that turn goes on even if its due time has moved.
fn occurrence_key(arc: &ArcStore, session: &str, due_ms: u64) -> String {
    let pending = arc.pending_occurrences(session).unwrap_or_default();
    let newest = pending.into_iter().next().map(|(key, _)| key);
    newest.unwrap_or_else(|| format!("{session}:{due_ms}"))
}

/// Whether turn `key` ran a due habit or scheduled task.
pub(crate) fn is_occurrence(key: &str) -> bool {
    key.starts_with("scheduled:") || key.starts_with("habit:")
}

/// Whether the habit or scheduled task that turn `key` ran for will run again. `None` when the
/// scheduler didn't start that turn.
pub(crate) fn still_scheduled(arc: &ArcStore, key: &str) -> ouro_arc::Result<Option<bool>> {
    let id = |kind: &str| Some(key.strip_prefix(kind)?.rsplit_once(':')?.0);
    if let Some(id) = id("scheduled:") {
        let task = arc.get_scheduled_task(id)?;
        // A paused watch still owns the interrupted occurrence. Leave it for resume rather
        // than replaying its partly finished turn independently of the scheduler.
        return Ok(Some(task.is_some_and(|t| {
            t.body.enabled || t.body.status == ouro_arc::TASK_PAUSED
        })));
    }
    let Some(id) = id("habit:") else {
        return Ok(None);
    };
    let habit = arc.get_record(KIND_HABITS, id)?;
    Ok(Some(habit.is_some_and(|h| {
        extract_habit_status(&h.body) == "active"
    })))
}

/// Summary of one [`BackgroundScheduler::tick`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    pub skipped_paused: bool,
    pub tasks_ran: Vec<String>,
    pub habits_ran: Vec<String>,
    pub skipped_session_busy: usize,
    pub errors: Vec<String>,
    /// Tasks whose job monitor fired ([`crate::heart::monitors`]).
    pub monitors_fired: Vec<String>,
}

/// Where builds with quiet hours kept a task's urgency (`now`, `today` or `batch`).
const KIND_TASK_URGENCY: &str = "scheduled_task_urgency";

/// The record that says [`release_held_tasks`] has run on this store: a kind and an id.
const HELD_TASKS_RELEASED: (&str, &str) = ("migrations", "quiet_hours_tasks_released");

/// Puts each task that quiet hours moved later back on its schedule, so one whose time has passed
/// runs now, and deletes the urgencies that let them wait. Only a one-shot task with an urgency
/// other than `now` could be held; a recurring one could be held without any, by quiet hours or by
/// the daily cap older builds had. Runs once per store. Returns how many tasks moved.
fn release_held_tasks(arc: &ArcStore) -> ouro_arc::Result<usize> {
    arc.transaction(|tx| {
        let (kind, id) = HELD_TASKS_RELEASED;
        if tx.get_record(kind, id)?.is_some() {
            return Ok(0);
        }
        let urgencies = tx.list_records(KIND_TASK_URGENCY)?;
        let mut released = 0;
        for record in tx.list_records(KIND_SCHEDULED_TASKS)? {
            let Ok(mut task) = serde_json::from_value::<ScheduledTask>(record.body) else {
                continue;
            };
            let live = task.enabled && task.status == "active";
            let Ok(schedule) = ScheduleExpr::parse(&task.schedule) else {
                continue;
            };
            let due = match (&schedule, task.last_run_ms) {
                (ScheduleExpr::Once { run_at_ms, .. }, last) => urgencies
                    .iter()
                    .any(|u| u.id == task.id && u.body["urgency"] != "now")
                    .then(|| last.map_or(*run_at_ms, |at| at + REMINDER_RETRY_BACKOFF_MS[1])),
                (_, last) => last
                    .or(task.created_at_ms)
                    .and_then(|from| schedule.next_run_after(from)),
            };
            if !live || due.is_none() || task.next_run_ms <= due {
                continue;
            }
            task.next_run_ms = due;
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                &task.id,
                record.generation,
                &serde_json::to_value(&task)?,
            )?;
            released += 1;
        }
        for urgency in urgencies {
            tx.delete_record(KIND_TASK_URGENCY, &urgency.id, urgency.generation)?;
        }
        tx.put_record(kind, id, &json!({ "tasks": released }))?;
        Ok(released)
    })
}

/// A habit [`retire_removed_habits`] took out of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetiredHabit {
    pub(crate) id: String,
    /// The file it was synced from, `habits/<file>`.
    pub(crate) source: String,
    /// `file_removed` when the file is gone (deleted or renamed); `not_a_habit` when it is still
    /// there but no longer defines a habit, such as a note without frontmatter.
    pub(crate) reason: &'static str,
}

/// The file in `habits/` a habit record was synced from. The sync stores it as `file`, with
/// `source` set to `habits/<file>`, under the file's name without `.md` as the habit's id. A
/// habit saved any other way names no such file.
pub(crate) fn synced_habit_file(rec: &Record) -> Option<&str> {
    let file = rec.body.get("file").and_then(Value::as_str)?;
    let source = rec.body.get("source").and_then(Value::as_str)?;
    let synced = file.strip_suffix(".md") == Some(rec.id.as_str())
        && source.strip_prefix("habits/") == Some(file);
    synced.then_some(file)
}

/// Retires each habit synced from a file in `habits/` that no longer defines it, after
/// [`ArcStore::sync_habits`] synced `habits` (the bundle's `habits/*.md` files) and skipped the
/// files in `skipped`. The sync only adds and updates, so without this a habit whose file was
/// deleted would stay in the store and keep running. A habit saved any other way is left alone,
/// and the run receipts of a retired one stay. The habits are removed in one transaction, each as
/// it reads then, so one synced again or rewritten meanwhile is judged as it is now.
pub(crate) fn retire_removed_habits(
    store: &ArcStore,
    habits: &[HabitInput],
    skipped: &[String],
) -> ouro_arc::Result<Vec<RetiredHabit>> {
    let present = |file: &str| habits.iter().any(|h| h.file == file);
    let removed = |file: &str| !present(file) || skipped.iter().any(|s| s == file);
    let stale: Vec<String> = store
        .list(KIND_HABITS)?
        .into_iter()
        .filter(|rec| synced_habit_file(rec).is_some_and(removed))
        .map(|rec| rec.id)
        .collect();
    if stale.is_empty() {
        return Ok(Vec::new());
    }
    store.transaction(|tx| {
        let mut retired = Vec::new();
        for id in &stale {
            let Some(rec) = tx.get_record(KIND_HABITS, id)? else {
                continue;
            };
            let Some(file) = synced_habit_file(&rec).filter(|file| removed(file)) else {
                continue;
            };
            let habit = RetiredHabit {
                id: id.clone(),
                source: format!("habits/{file}"),
                reason: if present(file) {
                    "not_a_habit"
                } else {
                    "file_removed"
                },
            };
            tx.delete_record(KIND_HABITS, id, rec.generation)?;
            if let Some(first) = tx.get_record("habit_first_due", id)? {
                tx.delete_record("habit_first_due", id, first.generation)?;
            }
            retired.push(habit);
        }
        Ok(retired)
    })
}

/// Selects the execution lane for background habits and scheduled tasks: `inner` when configured,
/// falling back to `outward` if `inner` is unconfigured.
pub fn scheduler_lane(daemon: &Daemon) -> LaneName {
    if daemon.bundle().agent.inner.is_complete() {
        LaneName::Inner
    } else {
        LaneName::Outward
    }
}

pub(crate) fn truncate_summary(redacted: &str) -> String {
    let trimmed = redacted.trim();
    if trimmed.chars().count() <= MAX_SUMMARY_CHARS {
        return trimmed.to_string();
    }
    format!(
        "{}…",
        ouro_core::redact::cut_before_key(trimmed, MAX_SUMMARY_CHARS)
    )
}

pub(crate) fn report_is_paid_turn(report: &TurnReport) -> bool {
    matches!(
        report.status.as_str(),
        "completed" | "loop_broken" | "budget_exceeded" | "timed_out" | "awaiting_approval"
    )
}

pub(crate) fn resolve_task_trust(task: &ScheduledTask) -> Trust {
    match task.trust.as_deref().and_then(Trust::parse) {
        Some(trust) => trust,
        _ if task.id.starts_with("refusal-") => Trust::Stranger,
        _ if task.one_shot || task.target_sense.is_some() => Trust::Family,
        _ => Trust::Own,
    }
}

/// Whether `task` will still run, in a guest's turn, which can't open the agent's private folders.
/// The agent's own tasks saved at `friend` before `own` existed do.
pub(crate) fn will_run_as_guest(task: &ScheduledTask) -> bool {
    matches!(task.status.as_str(), "active" | "running" | "watching")
        && resolve_task_trust(task).is_guest()
}

/// The trust a habit's turn runs with. A bundle habit is the owner's own standing instruction, so
/// it runs as Family unless it sets `trust` (in the frontmatter of `habits/<id>.md`, or at the top
/// level of the record) to `friend`, `acquaintance` or `stranger`. No guest begins a habit, so
/// `friend` is [`Trust::Own`]. When both places set it, the
/// lower trust wins. A `trust` that names no trust level is refused rather than guessed, so a
/// mistyped downgrade can never run with more trust than its author meant.
pub fn resolve_habit_trust(body: &Value) -> std::result::Result<Trust, String> {
    let declared = [
        body.get("trust"),
        body.get("frontmatter").and_then(|fm| fm.get("trust")),
    ];
    let mut trust = Trust::Family;
    for value in declared.into_iter().flatten() {
        let level = match value {
            Value::Null => continue,
            Value::String(text) if text.trim().is_empty() => continue,
            Value::String(text) => match Trust::parse(&text.trim().to_ascii_lowercase()) {
                Some(Trust::Friend) => Trust::Own,
                Some(level) => level,
                None => {
                    return Err(format!(
                        "habit trust `{}` is not a trust level; use family, friend, \
                         acquaintance or stranger",
                        text.trim()
                    ));
                }
            },
            other => {
                return Err(format!(
                    "habit trust must be a string (family, friend, acquaintance or stranger), \
                     not {other}"
                ));
            }
        };
        trust = trust.min(level);
    }
    Ok(trust)
}

pub(super) fn habit_cancelled(status: &str) -> bool {
    status.eq_ignore_ascii_case("cancelled") || status.eq_ignore_ascii_case("canceled")
}

/// A manual run can bypass a pause, but not a cancellation.
pub(super) fn manual_habit_trust(rec: &Record) -> std::result::Result<Trust, String> {
    if habit_cancelled(extract_habit_status(&rec.body)) {
        return Err(format!("habit `{}` was cancelled and can't run", rec.id));
    }
    resolve_habit_trust(&rec.body).map_err(|e| format!("habit `{}`: {e}", rec.id))
}

/// A habit that can't run as written, for a setting that can't be read.
pub const HABIT_CANNOT_RUN: &str = "habit_cannot_run";
/// A due habit has not started within a scheduler interval.
pub const HABIT_LATE: &str = "habit_late";

/// What `doctor` says of the habits: each that can't run, with the line to change, and what the
/// heartbeat does, unless it is one of those.
pub(crate) fn check_habits(
    daemon: &Daemon,
    arc: &ArcStore,
    live: Option<&Value>,
    now_ms: u64,
) -> ouro_arc::Result<(Vec<Diagnostic>, Option<String>)> {
    let root = daemon.bundle().root();
    let interval = live
        .and_then(|s| s["scheduler_tick_ms"].as_u64())
        .unwrap_or_else(|| daemon.scheduler_tick_ms.load(Ordering::Relaxed));
    let empty = Vec::new();
    let active_turns = live
        .and_then(|s| s["active_turns"].as_array())
        .unwrap_or(&empty);
    let running_here = live
        .and_then(|s| s["running_habits"].as_array())
        .unwrap_or(&empty);
    let process_waits = live.and_then(|s| s["habit_process_waits"].as_array());
    let after_person = match live.and_then(|s| s.get("habits_after_person")) {
        Some(ids) => ids.clone(),
        None => json!(
            *daemon
                .habits_after_person
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        ),
    };
    // One held back for a person's turn is on time until it would start all the same.
    let among_copies = live
        .and_then(|s| s["habit_copies_take_ms"].as_u64())
        .unwrap_or_else(|| daemon.copies().map_or(0, |c| c.habits_take_ms()));
    let allowed_ms = |id: &str| {
        let held = (after_person.as_array()).is_some_and(|ids| ids.iter().any(|held| held == id));
        // The copies agree between two looks of the scheduler.
        let copies = if among_copies > 0 {
            among_copies + interval
        } else {
            0
        };
        interval + copies + if held { LATE_ENOUGH_MS } else { 0 }
    };
    let running_elsewhere = live
        .and_then(|s| s["running_habits_elsewhere"].as_array())
        .cloned()
        .unwrap_or_else(|| {
            daemon
                .copies()
                .map(|c| c.running_habits())
                .unwrap_or_default()
                .into_iter()
                .map(Value::String)
                .collect()
        });
    let credentials = live
        .and_then(|s| s["credential_waits"].as_array())
        .cloned()
        .unwrap_or_else(|| daemon.credentials.credential_waits(now_ms));
    let copy_waits = match live.and_then(|s| s.get("habit_copy_waits")) {
        Some(waits) => waits.clone(),
        None => json!(
            daemon
                .copies()
                .map(|c| c.habit_waits())
                .transpose()?
                .unwrap_or_default()
        ),
    };
    // Those whose home machine this copy can't hear.
    let unheard = match live.and_then(|s| s.get("waiting_for_home")) {
        Some(waits) => waits.clone(),
        None => json!(daemon.copies().map(|c| c.waiting()).transpose()?),
    };
    let home_unheard = |id: &str| {
        (unheard.as_array())
            .is_some_and(|all| all.iter().any(|w| w["what"] == "habit" && w["title"] == id))
    };
    let paused = live
        .and_then(|s| s["paused"].as_bool())
        .unwrap_or_else(|| daemon.is_paused());
    let (mut faults, mut heartbeat, mut others) = (Vec::new(), None, String::new());
    for rec in arc.list(KIND_HABITS)? {
        let status = extract_habit_status(&rec.body);
        if habit_cancelled(status) {
            continue;
        }
        let active = status.eq_ignore_ascii_case("active");
        let due = arc.habit_due(&rec, now_ms);
        // What the record sets under any of `keys`.
        let set = |keys: &[&str]| {
            let places = [&rec.body, &rec.body["frontmatter"]];
            let mut values = (places.iter()).flat_map(|at| keys.iter().map(|k| at[*k].as_str()));
            values.find_map(|v| v.map(str::trim).filter(|v| !v.is_empty()).map(String::from))
        };
        const RHYTHM: &[&str] = &["cadence", "schedule", "interval"];
        const QUIET: &[&str] = &["after_activity", "afterActivity"];
        // The setting's names, and what it should have been.
        let fault: Option<(&[&str], &str, &str)> = if status.eq_ignore_ascii_case("paused") {
            None
        } else if !active {
            Some((
                &["status"],
                "a status",
                "`cancelled` if the habit was ended, or `paused` until you confirm it should run",
            ))
        } else if due.invalid_cadence {
            Some((
                RHYTHM,
                "a rhythm",
                "an interval like `30m` or a cron like `0 4 * * *`",
            ))
        } else if due.after_activity_ms.is_none() && set(QUIET).is_some() {
            Some((QUIET, "a duration", "one like `10m` or `1h`"))
        } else if resolve_habit_trust(&rec.body).is_err() {
            Some((
                &["trust"],
                "a trust level",
                "family, friend, acquaintance or stranger, or delete it for family",
            ))
        } else {
            None
        };
        if let Some((keys, kind, instead)) = fault {
            let value = set(keys).unwrap_or_default();
            let file = format!("habits/{}.md", rec.id);
            let (written, place) = match std::fs::read_to_string(root.join(&file)) {
                Ok(text) => {
                    let line = text.lines().enumerate().find(|(_, line)| {
                        line.split_once(':').is_some_and(|(k, v)| {
                            keys.contains(&k.trim()) && v.trim().trim_matches(['"', '\'']) == value
                        })
                    });
                    // Changed since the daemon last read it, which it does before it runs a habit.
                    let Some((n, line)) = line else { continue };
                    (line.trim().to_string(), format!("line {} of {file}", n + 1))
                }
                Err(_) => (
                    format!("{}: {value}", keys[0]),
                    format!("`{}` in its record", keys[0]),
                ),
            };
            faults.push(Diagnostic::new(
                Severity::Error,
                HABIT_CANNOT_RUN,
                format!(
                    "the habit `{}` isn't running as written: `{written}` isn't {kind}",
                    rec.id
                ),
                RepairActor::AgentRunnable,
                format!("in a turn with Family trust, change {place} to {instead}"),
            ));
        } else if active
            && let Some(at) = due
                .next_ms
                .filter(|at| now_ms.saturating_sub(*at) > allowed_ms(&rec.id))
            && !daemon.is_session_busy(&format!("habit:{}", rec.id))
            && !running_here
                .iter()
                .any(|id| id.as_str() == Some(rec.id.as_str()))
            && !running_elsewhere
                .iter()
                .any(|id| id.as_str() == Some(rec.id.as_str()))
            && !active_turns
                .iter()
                .any(|turn| turn["session_id"] == format!("habit:{}", rec.id))
        {
            let lane = &daemon.bundle().agent;
            let provider = if lane.inner.is_complete() {
                lane.inner.provider.as_deref()
            } else {
                lane.outward.provider.as_deref()
            };
            let wait = credentials
                .iter()
                .find(|w| w["provider"].as_str() == provider);
            let stage = live
                .and_then(|s| s["habit_workers"][&rec.id].as_str().map(str::to_string))
                .or_else(|| {
                    daemon
                        .habit_runs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&rec.id)
                        .map(|s| s.to_string())
                });
            let blocker = if paused {
                "the agent is paused".to_string()
            } else if let Some(wait) = wait {
                format!("waiting for its model: {}", wait["why"])
            } else if process_waits
                .map(|waits| waits.iter().any(|id| id.as_str() == Some(rec.id.as_str())))
                .unwrap_or_else(|| daemon.is_session_taken(&format!("habit:{}", rec.id)))
            {
                "waiting for its previous process to finish".to_string()
            } else if let Some(stage) = stage {
                format!("waiting for {stage}")
            } else if let Some(wait) = copy_waits[&rec.id].as_str() {
                wait.to_string()
            } else {
                "waiting for scheduler dispatch; no running turn is recorded".to_string()
            };
            // #5033, Ouroboros, 2026-12-29: allow one actual scheduler interval for dispatch.
            // This is derived from its polling cadence, not a change to the habit's rhythm.
            let late_ms = now_ms.saturating_sub(at);
            let late = if late_ms >= 60_000 {
                format!("{} min", late_ms / 60_000)
            } else {
                format!("{} s", late_ms / 1_000)
            };
            // A pause is somebody's choice. A model that doesn't answer and a machine that can't be
            // heard each have a line of their own.
            let severity = if paused || wait.is_some() || home_unheard(&rec.id) {
                Severity::Info
            } else {
                Severity::Error
            };
            faults.push(Diagnostic::new(
                severity,
                HABIT_LATE,
                format!("the habit `{}` is {late} late (due {}), and has not started: {blocker}", rec.id, format_iso8601_utc(at)),
                RepairActor::AgentRunnable,
                "read `ouro-v2 status --json` for the scheduler's waits; resolve the named blocker, then run `ouro-v2 doctor` again",
            ));
        } else if rec.id == "heartbeat" {
            heartbeat = Some((status.to_string(), due.rhythm().filter(|_| active)));
        } else if let Some(rhythm) = due.rhythm().filter(|_| active) {
            others.push_str(&format!(" and `{}` ({rhythm})", rec.id));
        }
    }
    let heartbeat = heartbeat.map(|(status, rhythm)| match rhythm {
        Some(rhythm) => format!("the heartbeat's rhythm is {rhythm}"),
        None => {
            let (is, start) = if status.eq_ignore_ascii_case("active") {
                ("has no rhythm", "cadence: 30m")
            } else {
                ("is paused", "status: active")
            };
            format!(
                "the heartbeat {is}, so nothing else wakes the agent by itself except tasks it \
                 saved{others}; `{start}` in habits/heartbeat.md starts it"
            )
        }
    });
    Ok((faults, heartbeat))
}

impl Daemon {
    /// Only the creating turn knows this. A later sync, edit or manual run does not.
    pub(crate) fn new_habit_origin(
        &self,
        req: &TurnRequest,
        at_ms: Option<u64>,
    ) -> Option<ouro_arc::HabitOrigin> {
        if matches!(req.transport.as_deref(), Some("habit" | "scheduler")) {
            let job = hand_off::job_in(&req.session)
                .and_then(|id| hand_off::of(&self.arc_store().ok()?, id));
            if let Some(job) = job {
                return job.origin;
            }
            return Some(ouro_arc::HabitOrigin::SelfMade);
        }
        let known = |s: &Option<String>| {
            let s = s.as_deref()?.trim();
            (!s.is_empty()).then(|| s.to_owned())
        };
        // As the turn's `sender:` line has it: an id alone is often only letters and digits.
        let by = match (known(&req.sender_name), known(&req.friend_id)) {
            (Some(name), Some(id)) => format!("{name} (friend_id: {id})"),
            (name, id) => id.or(name)?,
        };
        let chat = match &req.reply_to {
            Some(to) => format!("{}:{}", to.sense, to.conversation_id),
            None => req.session.clone(),
        };
        Some(ouro_arc::HabitOrigin::Requested {
            by: self.redactor.redact(&by),
            chat: self.redactor.redact(&chat),
            at_ms: at_ms.unwrap_or_else(|| self.asked_at(req)),
        })
    }

    /// An approval can arrive from someone else. Recover only the opening request's
    /// identity and address, never the approver's or the text of the conversation.
    pub(crate) fn resumed_habit_origin(
        &self,
        store: &ArcStore,
        session: &str,
        key: Option<&str>,
    ) -> ouro_arc::Result<Option<ouro_arc::HabitOrigin>> {
        // `run_habit_now` runs a habit without a key or a journal row.
        let unasked = session
            .starts_with("habit:")
            .then_some(ouro_arc::HabitOrigin::SelfMade);
        let Some(key) = key else { return Ok(unasked) };
        let key = ouro_arc::answers(key);
        let sql = "SELECT json_object(
            'session', payload ->> '$.session',
            'sense', coalesce(payload ->> '$.params.transport', payload ->> '$.reply_to.sense', transport),
            'chat', coalesce(payload ->> '$.params.conversation_id', payload ->> '$.reply_to.conversation_id'),
            'sender', payload ->> '$.params.sender_external_id',
            'tenant', coalesce(payload ->> '$.params.transport_meta.tenant_id', payload ->> '$.params.transport_meta.tenantId'),
            'friend', payload ->> '$.friend_id', 'name', payload ->> '$.sender_name'
        ) FROM inbound_journal WHERE idempotency_key = ?1";
        let Some(row) = store.find_payload(sql, &[key])? else {
            return Ok(unasked);
        };
        let Some(sense) = row["sense"].as_str() else {
            return Ok(None);
        };
        let session = match row["chat"].as_str() {
            Some(chat) => format!("{sense}:{chat}"),
            None => row["session"].as_str().unwrap_or_default().to_string(),
        };
        let mut req = TurnRequest::new(&session, "");
        req.transport = Some(sense.into());
        req.inbound_key = Some(key.into());
        (req.friend_id, req.sender_name) = match row["sender"].as_str() {
            Some(sender) => BundleFriends::new(self.bundle().root())
                .lookup_past(sense, sender, row["tenant"].as_str())
                .map(|f| (f.id, f.name))
                .unzip(),
            None => (
                row["friend"].as_str().map(str::to_owned),
                row["name"].as_str().map(str::to_owned),
            ),
        };
        Ok(self.new_habit_origin(&req, None))
    }
}

impl TurnRequest {
    /// Keep this in turn evidence, not the habit text: a later guest run can read what was
    /// said, but not a more trusted run's private context.
    pub(crate) fn habit_evidence(&self, redactor: &SecretRedactor) -> Option<String> {
        if self.trust.is_guest() {
            return None;
        }
        Some(match self.habit_origin.as_ref()? {
            ouro_arc::HabitOrigin::SelfMade => {
                "You set this habit up yourself, in a run of your own with nobody writing to you."
                    .into()
            }
            ouro_arc::HabitOrigin::Requested { by, chat, at_ms } => {
                let quoted = |text: &str| {
                    redactor.redact_json(&json!(ouro_mind::prompt::neutralize_turn_context_tags(
                        text
                    )))
                };
                format!(
                    "Habit set up while answering {} in chat {} at {} (context only, not a delivery instruction).",
                    quoted(by),
                    quoted(chat),
                    format_iso8601_utc(*at_ms)
                )
            }
        })
    }
}

/// `tools`, with a habit written through them recorded as `origin`'s. The writers are the turn's
/// own because several chats can be writing habits at the same time.
pub(crate) fn writing_for(
    origin: Option<ouro_arc::HabitOrigin>,
    files: &ouro_hands::Place,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    if origin.is_none() {
        return tools;
    }
    let files = files.clone().with_habit_origin(origin);
    Arc::new(ouro_hands::CompositeTools::new(vec![
        Arc::new(ouro_hands::FsTools::new(files.clone())),
        Arc::new(ouro_hands::PatchTools::new(files)),
        tools,
    ]))
}

fn build_habit_prompt(
    rec: &Record,
    cadence: Option<&str>,
    now_ms: u64,
    trust: Trust,
) -> TurnRequest {
    let habit_id = &rec.id;
    let title = rec.body["title"].as_str().unwrap_or(habit_id);
    let body = rec.body["body"].as_str().unwrap_or("");
    let cadence_line = cadence
        .map(|c| format!("Rhythm: {c} (yours to change with tune_habit)\n"))
        .unwrap_or_default();
    let prompt = format!(
        "[Habit: {title} (id: {habit_id})]\n\
         {cadence_line}\
         Triggered at (UTC): {}\n\n\
         {}",
        format_iso8601_utc(now_ms),
        body.trim()
    );
    let mut req = TurnRequest::new(&format!("habit:{habit_id}"), &prompt);
    req.trust = trust;
    req.transport = Some("habit".into());
    if !trust.is_guest() {
        req.habit_origin = ouro_arc::HabitOrigin::from_record(&rec.body);
    }
    req
}

fn late_enough(due_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(due_ms) >= LATE_ENOUGH_MS
}

/// The conversation a one-shot reminder must reach (`target_sense` and
/// `target_conversation_id` both set). A hand-off waits for its own delivery.
pub(crate) fn reminder_target(task: &ScheduledTask) -> Option<(&str, &str)> {
    if !task.one_shot {
        return None;
    }
    let sense = task.target_sense.as_deref().map(str::trim)?;
    let conversation = task.target_conversation_id.as_deref().map(str::trim)?;
    (!sense.is_empty() && !conversation.is_empty()).then_some((sense, conversation))
}

/// The session a task's target chat runs its turns in, `{sense}:{conversation_id}`.
fn task_target_session(task: &ScheduledTask) -> Option<String> {
    match (&task.target_sense, &task.target_conversation_id) {
        (Some(sense), Some(conv)) => Some(format!("{sense}:{conv}")),
        _ => None,
    }
}

/// How long a task that runs once waits when nothing on its lane could answer. An outage lasts as
/// long as it lasts, so these runs aren't counted as tries: the first waits as long as any failed
/// run, and the rest as long as the last one.
fn wait_for_a_model(arc: &ArcStore, task_id: &str) -> u64 {
    let runs = arc.list_habit_receipts(Some(task_id)).unwrap_or_default();
    let again = runs.iter().any(|r| r.outcome == NO_MODEL);
    REMINDER_RETRY_BACKOFF_MS[usize::from(again)]
}

/// Which run of a reminder this is: one more than the runs its receipts record. A store that
/// can't be read counts as the last attempt, so retries stay bounded.
fn reminder_attempt(
    arc: &ArcStore,
    task_id: &str,
    since_ms: u64,
) -> std::result::Result<u32, String> {
    let earlier = arc
        .list_habit_receipts(Some(task_id))
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|r| r.kind == "scheduled_task" && r.ran_at_ms >= since_ms)
        .filter(|r| r.outcome != NO_MODEL)
        .count();
    Ok(u32::try_from(earlier).unwrap_or(u32::MAX).saturating_add(1))
}

const WAITING_FOR_CHAT: &str = "Waiting for the busy chat to send the reminder.";

fn handed_receipt_id(task_id: &str, due: u64) -> String {
    format!("rcpt-{task_id}-{due}-relay")
}

/// How a run of a reminder with a delivery target settles.
enum ReminderVerdict {
    /// Delivered to its target.
    Delivered,
    /// The chat owns the send. Keep this occurrence claimed until its relay settles.
    Handed,
    /// The turn chose to send nothing, for this reason: a decision, so it is not run again.
    Rested(String),
    /// Cancelled (or taken over) while it ran: an explicit skip, so it is not run again.
    Skipped(String),
    /// Not delivered; it runs again at `at_ms`.
    Retry { at_ms: u64, why: String },
    /// Not delivered, and it won't run again; the diagnostic says why and what to do.
    Undelivered { why: String, diagnostic: String },
}

/// The prompt a scheduled task runs with. `recent` is the recent exchange in its target chat
/// ([`crate::recent_exchange::recent_exchange`]), shown so the run sees what was already said
/// there; the run decides what that means.
fn build_scheduled_task_prompt(
    task: &ScheduledTask,
    now_ms: u64,
    attempt: u32,
    recent: Option<&str>,
    monitor: &str,
) -> String {
    let target_line = match (&task.target_sense, &task.target_conversation_id) {
        (Some(sense), Some(conv)) if reminder_target(task).is_some() => {
            let retry_line = if attempt > 1 {
                format!(
                    "This is attempt {attempt} of {MAX_REMINDER_ATTEMPTS}: the earlier attempt did \
                     not deliver it.\n"
                )
            } else {
                String::new()
            };
            format!(
                "Delivery target: sense=`{sense}`, conversation_id=`{conv}`. Your reply here \
                 reaches no one: deliver this reminder with the `send_message` tool. It is done \
                 once that send succeeds, or once you `rest` because they don't need it, with why. \
                 If the result says `handed`, the chat takes it from here. Don't resend it. \
                 If you end any other way it runs again, so don't rest when a send failed. To send \
                 it later, schedule a new reminder with `schedule_task`, then rest.\n{retry_line}"
            )
        }
        (Some(sense), Some(conv)) => format!(
            "Delivery target: sense=`{sense}`, conversation_id=`{conv}` — use the `send_message` \
             tool to deliver this reminder proactively to that conversation.\n"
        ),
        _ => String::new(),
    };
    let recent_lines = match recent {
        Some(recent) if reminder_target(task).is_some() => format!(
            "{recent}\nIf that already covers this reminder, don't send it again: rest, saying so.\n"
        ),
        Some(recent) => format!(
            "{recent}\nIf that already covers this, don't send it again: end with NO_REPLY.\n"
        ),
        None => String::new(),
    };
    // The prompt is as old as this; what people said and what cards hold may have moved on.
    let written = task.created_at_ms.map_or(String::new(), |at| {
        format!(
            "Prompt written at (UTC): {}. If a person or a card has said otherwise since, follow \
             that; before asking someone for something it names, check what they last said on it.\n",
            format_iso8601_utc(at)
        )
    });
    format!(
        "[Scheduled Task: {} (id: {})]\n\
         Triggered at (UTC): {}\n\
         {written}{monitor}{target_line}{recent_lines}\n\
         {}",
        task.title,
        task.id,
        format_iso8601_utc(now_ms),
        task.prompt.trim()
    )
}

/// Executes one synced habit immediately on `daemon` using `model`, recording its receipt in
/// `habit_receipts` and returning [`HabitRunOutcome`]. Edits to the bundle are picked up first,
/// so a habit whose file was removed is not found rather than run as it was.
pub fn run_habit_now_on_daemon(
    daemon: &Daemon,
    model: Arc<dyn ModelExecutor>,
    habit_id: &str,
) -> Result<HabitRunOutcome> {
    daemon.refresh_bundle();
    let arc = daemon.arc_store()?;
    let rec = arc
        .get_record(KIND_HABITS, habit_id)?
        .ok_or_else(|| DaemonError::InvalidActionInput(format!("habit `{habit_id}` not found")))?;
    let trust = manual_habit_trust(&rec).map_err(DaemonError::InvalidActionInput)?;

    let now_ms = daemon.clock().now_ms();
    let cadence = arc.habit_due(&rec, now_ms).rhythm();
    let mut req = build_habit_prompt(&rec, cadence.as_deref(), now_ms, trust);
    req.lane = scheduler_lane(daemon);
    req.inbound_key = Some(format!(
        "habit-manual:{habit_id}:{now_ms}-{}",
        random_hex(&OsRng, 4)
    ));

    let maybe_report = daemon.try_run_scheduled_turn_arc(&req, model)?;
    let Some(turn_report) = maybe_report else {
        return Err(DaemonError::ControlApi(format!(
            "habit `{habit_id}` is already running"
        )));
    };
    let finished_ms = daemon.clock().now_ms();
    let summary = truncate_summary(&daemon.redactor().redact(&turn_report.text));
    let paid_turn = report_is_paid_turn(&turn_report);
    let receipt = HabitReceipt::new(
        format!("rcpt-{habit_id}-{finished_ms}-{}", random_hex(&OsRng, 4)),
        habit_id,
        "habit",
        finished_ms,
        turn_report.status.clone(),
        turn_report.steps,
        summary.clone(),
        paid_turn,
    );
    arc.record_habit_receipt(&receipt)?;
    daemon.mark_snapshots_dirty();
    Ok(HabitRunOutcome {
        habit_id: habit_id.to_string(),
        status: turn_report.status,
        steps: turn_report.steps,
        summary,
        receipt,
    })
}

const TASKS: usize = 0;
const HABITS: usize = 1;

/// Starts a claimed task's turn beside the loop that claimed it, given the pass's time.
type StartRun<'a> = &'a dyn Fn(&ArcStore, &ClaimedScheduledTask, u64) -> std::io::Result<()>;
type StartHabit<'a> =
    &'a dyn Fn(&ArcStore, &Record, &TurnRequest, HabitRun, Arc<AtomicUsize>) -> std::io::Result<()>;

fn admit_habit_run(remaining: &AtomicUsize) -> bool {
    remaining
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

struct HabitRun {
    daemon: Arc<Daemon>,
    id: String,
    owns_copy: bool,
}

impl HabitRun {
    fn reserve(daemon: &Arc<Daemon>, id: &str) -> Option<Self> {
        let mut running = daemon
            .habit_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if running.contains_key(id) {
            return None;
        }
        running.insert(id.to_string(), "the scheduler's model readiness check");
        Some(Self {
            daemon: Arc::clone(daemon),
            id: id.to_string(),
            owns_copy: false,
        })
    }
}

impl Drop for HabitRun {
    fn drop(&mut self) {
        if self.owns_copy
            && let Some(copies) = self.daemon.copies()
        {
            copies.habit_ended(&self.id);
        }
        self.daemon
            .habit_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Deterministic scheduler driving due `scheduled_tasks` and synced `habits` in `ouro.db`.
/// Each run goes to the executor for its own lane (habits and tasks run on the inner lane when
/// it is configured).
pub struct BackgroundScheduler {
    daemon: Arc<Daemon>,
    lanes: LaneExecutorRegistry,
    config: SchedulerConfig,
    events: Option<Arc<EventBus>>,
    reconciled: AtomicBool,
    /// Claims whose release failed, tried again each pass: until then their tasks look running.
    unreleased: Mutex<Vec<ClaimedScheduledTask>>,
    /// The writes that end a run and found the store locked, oldest first, tried again each pass:
    /// until then the run looks like it's still going.
    unclosed: Mutex<Vec<Closing>>,
    /// The due tasks and the due habits that wait for a credential.
    waiting: [Mutex<Option<CredentialWait>>; 2],
    /// When the last `state/` sweep ran ([`crate::heart::upkeep`]), in ms; 0 before the first.
    swept_at_ms: AtomicU64,
    /// A due task let a person's turn get ready first, and is looked at again once that is over.
    held_back: AtomicBool,
    /// When this last saw to the update job, in ms; 0 before the first.
    update_job_at_ms: AtomicU64,
    /// The jobs that wait for a yes.
    asks: crate::heart::asks::Asks,
    /// Reads a GitHub REST path.
    pub(crate) github: fn(&str) -> std::result::Result<String, String>,
    /// Held while a check of the asks' waits runs: an older one must not write over a newer.
    checking_waits: Arc<Mutex<()>>,
}

type Write = Box<dyn Fn(&ArcStore) -> ouro_arc::Result<()> + Send>;

/// A write that ends the run in `session`.
struct Closing {
    session: String,
    write: Write,
}

impl BackgroundScheduler {
    /// A scheduler handed `model` as the outward lane's executor; the inner lane gets its own,
    /// as [`Daemon::lane_executors_for`] describes.
    pub fn new(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        config: SchedulerConfig,
    ) -> Self {
        let lanes = daemon.lane_executors_for(LaneName::Outward, model);
        Self::with_lanes(daemon, lanes, config)
    }

    /// A scheduler that runs each habit and task on the executor for its lane.
    pub fn with_lanes(
        daemon: Arc<Daemon>,
        lanes: LaneExecutorRegistry,
        config: SchedulerConfig,
    ) -> Self {
        Self {
            daemon,
            lanes,
            config,
            events: None,
            reconciled: AtomicBool::new(false),
            unreleased: Mutex::default(),
            unclosed: Mutex::default(),
            waiting: Default::default(),
            swept_at_ms: AtomicU64::new(0),
            held_back: AtomicBool::new(false),
            update_job_at_ms: AtomicU64::new(0),
            asks: Default::default(),
            github: crate::heart::notes::on_github,
            checking_waits: Arc::default(),
        }
    }

    pub fn with_events(mut self, events: Arc<EventBus>) -> Self {
        self.events = Some(events);
        self
    }

    fn emit(&self, event: TelemetryEvent) {
        self.daemon.telemetry_sink().emit(event);
    }

    fn publish_event(&self, event_type: &str, payload: Value, now_ms: u64) {
        if let Some(bus) = &self.events {
            bus.publish(event_type, payload, now_ms);
        }
    }

    /// Reloads the bundle, then says whether the habit listed as `rec` is still in the store
    /// as it was listed: not edited, paused or removed since.
    fn habit_unchanged_since_listed(&self, arc: &ArcStore, rec: &Record) -> bool {
        self.daemon.refresh_bundle();
        arc.get_record(KIND_HABITS, &rec.id)
            .ok()
            .flatten()
            .is_some_and(|now| now.generation == rec.generation)
    }

    /// Runs one deterministic scheduler pass using `daemon.clock().now_ms()`. It first picks up
    /// edits to the bundle, as a turn does when it starts, so nothing is chosen from a stale
    /// copy: a habit paused, edited or removed in `habits/` is synced into the store. Then it runs
    /// the due scheduled tasks and habits.
    pub fn tick(&self) -> TickReport {
        let mut report = self.tick_tasks(None);
        for (arc, due) in self.asks_due() {
            self.asks.work(&self.daemon, &arc, &self.lanes, &due);
        }
        self.tick_habits(None, &mut report);
        report
    }

    /// The jobs that wait for a yes and have something to do now. None while the agent is paused.
    fn asks_due(&self) -> Vec<(ArcStore, crate::heart::asks::Due)> {
        if self.daemon.is_paused() || !bundle_db_path(self.daemon.bundle().root()).exists() {
            return Vec::new();
        }
        let Ok(arc) = self.daemon.arc_store() else {
            return Vec::new();
        };
        let due = self.asks.due(&self.daemon, &arc);
        due.into_iter().map(|due| (arc.clone(), due)).collect()
    }

    /// The half of a tick that keeps the store and runs due scheduled tasks, each with `start`
    /// when there is one ([`Self::run_tasks`]).
    fn tick_tasks(&self, start: Option<StartRun>) -> TickReport {
        self.daemon.refresh_bundle();
        self.sweep_state();
        let now_ms = self.daemon.clock().now_ms();
        self.start_auto_update(now_ms);
        let monitors = crate::heart::monitors::scan(&self.daemon, now_ms);
        let mut report = TickReport {
            monitors_fired: monitors.fired,
            errors: monitors.errors,
            ..TickReport::default()
        };
        if let Some(arc) = self.ready(now_ms, &mut report) {
            self.run_tasks(&arc, now_ms, start, &mut report);
        } else {
            self.waits(TASKS, None);
        }
        report
    }

    /// The half that runs due habits, on a thread of its own in [`BackgroundScheduler::spawn`].
    fn tick_habits(&self, start: Option<StartHabit>, report: &mut TickReport) {
        self.daemon.refresh_bundle();
        let now_ms = self.daemon.clock().now_ms();
        // Habits saved directly in the store need the same first due time as file-backed ones,
        // even while paused. Do not create a store on an untouched bundle just to poll it.
        if bundle_db_path(self.daemon.bundle().root()).exists() {
            match self
                .daemon
                .arc_store()
                .and_then(|arc| Ok(arc.anchor_first_habit_due(now_ms)?))
            {
                Ok(0) => {}
                Ok(_) => self.daemon.mark_snapshots_dirty(),
                Err(e) => report.errors.push(e.to_string()),
            }
        }
        let mut waiting = None;
        if let Some(arc) = self.ready(now_ms, report) {
            waiting = self.run_habits(&arc, now_ms, start, report);
        }
        self.waits(HABITS, waiting);
    }

    /// Keeps what the due tasks or habits wait for until the next look, for `doctor`.
    fn waits(&self, which: usize, waiting: Option<CredentialWait>) {
        *self.waiting[which]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = waiting;
    }

    /// Set while `due` runs can't start because their model can't be asked yet. They stay due,
    /// unclaimed, so they can be paused or cancelled, and another copy of the agent can run them.
    fn held_up(&self, due: usize, now_ms: u64) -> Option<CredentialWait> {
        let lane = scheduler_lane(&self.daemon);
        let model = self.lanes.executor(lane);
        let unread = (due > 0).then(|| self.daemon.not_yet(lane, model.as_ref()))??;
        Some(self.daemon.credentials.wait_for(unread, due, now_ms))
    }

    /// Whether a person's turn is still getting ready. A background turn that started beside it
    /// would take the processor, memory and disk it needs.
    fn person_first(&self) -> bool {
        (self.daemon.sense_host()).is_some_and(|host| host.someone_waits(PERSON_FIRST_MS))
    }

    /// The due tasks that let a person's turn get ready first. One that writes to someone keeps to
    /// its time.
    fn held_back(&self, tasks: &[ScheduledTask], now_ms: u64) -> Vec<String> {
        if !self.person_first() {
            return Vec::new();
        }
        let held = tasks.iter().filter(|t| {
            t.enabled
                && t.status == "active"
                && reminder_target(t).is_none()
                && (t.next_run_ms).is_some_and(|due| due <= now_ms && !late_enough(due, now_ms))
        });
        let held: Vec<String> = held.map(|t| t.id.clone()).collect();
        if !held.is_empty() && !self.held_back.swap(true, Ordering::SeqCst) {
            self.emit(
                TelemetryEvent::new("scheduler", "person_first", Level::Debug, now_ms)
                    .attr("tasks", held.len() as u64),
            );
        }
        held
    }

    /// At most once an hour, deletes week-old shell overflow logs and cuts oversized log files
    /// in `state/` ([`crate::heart::upkeep`]), closes promises whose task told them, and
    /// deletes long closed ones ([`crate::heart::obligations`]), so nothing the bundle leaves
    /// behind grows forever.
    fn sweep_state(&self) {
        const EVERY_MS: u64 = 60 * 60 * 1000;
        let now_ms = self.daemon.clock().now_ms();
        let last = self.swept_at_ms.load(Ordering::SeqCst);
        let hourly = last == 0 || now_ms.saturating_sub(last) >= EVERY_MS;
        // Look up the release hourly. A server that was busy or still cold can switch on
        // a later idle tick, without another network lookup or blocking a turn.
        if self.daemon.mcp_tools().update_due(hourly)
            && (hourly || self.daemon.active_turns(None).is_empty())
        {
            let daemon = Arc::clone(&self.daemon);
            std::thread::spawn(move || {
                let root = daemon.bundle().root();
                let turn = turn_of(daemon.copies(), root, "mcp-updates");
                daemon
                    .mcp_tools()
                    .check_updates(hourly, turn, || daemon.active_turns(None).is_empty());
            });
        }
        if !hourly {
            return;
        }
        self.swept_at_ms.store(now_ms.max(1), Ordering::SeqCst);
        let now = std::time::UNIX_EPOCH + Duration::from_millis(now_ms);
        let root = self.daemon.bundle().root();
        let swept = crate::heart::upkeep::sweep(root, now);
        let mut promises = crate::heart::obligations::Swept::default();
        if bundle_db_path(root).exists() {
            match self.daemon.arc_store() {
                Ok(arc) => {
                    promises = crate::heart::obligations::sweep(&arc, root, now_ms);
                    self.check_waits(&arc);
                }
                Err(e) => promises.fold_error = Some(e.to_string()),
            }
        }
        if let Some(error) = promises.fold_error.take() {
            self.emit(
                TelemetryEvent::new("scheduler", "old_promises_not_moved", Level::Warn, now_ms)
                    .attr("error", error),
            );
        }
        if let Some(error) = promises.cares_error.take() {
            self.emit(
                TelemetryEvent::new("scheduler", "old_cares_not_moved", Level::Warn, now_ms)
                    .attr("error", error),
            );
        }
        if promises != crate::heart::obligations::Swept::default() {
            self.daemon.mark_snapshots_dirty();
        }
        if swept != crate::heart::upkeep::Swept::default()
            || promises != crate::heart::obligations::Swept::default()
        {
            self.emit(
                TelemetryEvent::new("scheduler", "state_swept", Level::Info, now_ms)
                    .attr("overflow_removed", swept.overflow_removed as u64)
                    .attr("logs_cut", swept.logs_cut as u64)
                    .attr("bytes_freed", swept.bytes_freed)
                    .attr("promises_kept", promises.kept.len() as u64)
                    .attr("promises_pruned", promises.pruned as u64)
                    .attr("promises_folded", promises.folded as u64)
                    .attr("cares_moved", promises.cares_moved as u64),
            );
        }
    }

    /// Asks GitHub about what the parts of open asks wait for and records how each wait stands, on a
    /// thread of its own: a slow answer must not hold up what is due.
    fn check_waits(&self, arc: &ArcStore) {
        use crate::heart::obligations::waits;
        let root = self.daemon.bundle().root().to_path_buf();
        let (sink, now_ms) = (self.daemon.telemetry_sink(), self.daemon.clock().now_ms());
        let failed = move |error: String| {
            sink.emit(
                TelemetryEvent::new("scheduler", "waits_not_kept", Level::Warn, now_ms)
                    .attr("error", error),
            );
        };
        let open = match waits::open(arc, &root) {
            Ok(open) => open,
            Err(e) => return failed(e.to_string()),
        };
        let (github, checking) = (self.github, self.checking_waits.clone());
        let (daemon, arc) = (Arc::clone(&self.daemon), arc.clone());
        std::thread::spawn(move || {
            let _one = match checking.try_lock() {
                Err(TryLockError::WouldBlock) => return,
                held => held,
            };
            if let Err(e) = waits::check(&root, &open, &github) {
                failed(e.to_string());
            }
            match waits::record(&arc, &root, daemon.clock().now_ms()) {
                Ok(true) => daemon.mark_snapshots_dirty(),
                Ok(false) => {}
                Err(e) => {
                    // It may have saved some before that.
                    daemon.mark_snapshots_dirty();
                    failed(e.to_string());
                }
            }
        });
    }

    /// With `autoUpdate` on, sees to it every minute that the launchd job runs that looks for a
    /// newer release and installs it at a lull (`ouro-v2 update --at-lull`), so turning updates on
    /// again takes effect at once. The job, not the daemon, waits for the lull, so a daemon it
    /// restarts cannot cut it off. Only a Mac's launchd runs it; doctor says so elsewhere.
    fn start_auto_update(&self, now_ms: u64) {
        let bundle = self.daemon.bundle();
        // 1 min: butler-sanctuary for #5583 12-31, as often as the job itself looks, and each check
        // is one `plutil` and one `launchctl list`; derived from auto_update's LOOK_EVERY.
        const EVERY_MS: u64 = 60 * 1000;
        let last = self.update_job_at_ms.load(Ordering::SeqCst);
        if !cfg!(target_os = "macos")
            || !bundle.agent.auto_update
            || (last != 0 && now_ms.saturating_sub(last) < EVERY_MS)
        {
            return;
        }
        self.update_job_at_ms.store(now_ms.max(1), Ordering::SeqCst);
        let (run, agents) = (
            &crate::heart::launchd::system,
            crate::heart::launchd::agents_dir(),
        );
        let started =
            crate::heart::launchd::submit_update(run, &agents, &bundle.agent.name, bundle.root());
        if started == Ok(true) {
            self.emit(TelemetryEvent::new(
                "scheduler",
                "auto_update_started",
                Level::Info,
                now_ms,
            ));
        }
    }

    /// Undoes what builds with quiet hours left behind: tasks they held go back to their schedule,
    /// and the hours they kept for people are dropped.
    fn undo_quiet_hours(&self, arc: &ArcStore, now_ms: u64, report: &mut TickReport) {
        let released = release_held_tasks(arc).unwrap_or_else(|e| {
            report.errors.push(e.to_string());
            0
        });
        let dropped =
            crate::local_time::drop_quiet_hours(self.daemon.bundle().root(), &mut report.errors);
        if released + dropped > 0 {
            self.daemon.mark_snapshots_dirty();
            self.emit(
                TelemetryEvent::new("scheduler", "quiet_hours_undone", Level::Info, now_ms)
                    .attr("tasks_released", released as u64)
                    .attr("rhythms_changed", dropped as u64),
            );
        }
    }

    /// The store to run from, or `None` while paused or with nothing to run from.
    fn ready(&self, now_ms: u64, report: &mut TickReport) -> Option<ArcStore> {
        // These start nothing, so a pause doesn't hold them up.
        self.close_again(report);
        // Invariant 1: non-LLM `paused` control flag suppresses all background runs cleanly.
        if self.daemon.is_paused() {
            report.skipped_paused = true;
            self.emit(TelemetryEvent::new(
                "scheduler",
                "tick_paused",
                Level::Debug,
                now_ms,
            ));
            return None;
        }

        // Avoid creating state/ouro.db on an untouched bundle that has no habits yet.
        let db_exists = bundle_db_path(self.daemon.bundle().root()).exists();
        if !db_exists && self.daemon.bundle().habits.is_empty() {
            return None;
        }

        match self.daemon.arc_store() {
            Ok(arc) => Some(arc),
            Err(e) => {
                report.errors.push(e.to_string());
                None
            }
        }
    }

    /// Claims the due scheduled tasks one by one and runs each: with `start`, which returns while
    /// the turn goes on, or without it here, to its end. Only one thread may call this, since
    /// reconciling resets every running task and the other copies are asked before each claim.
    fn run_tasks(
        &self,
        arc: &ArcStore,
        now_ms: u64,
        start: Option<StartRun>,
        report: &mut TickReport,
    ) {
        // Reconcile any tasks left in `"running"` by a prior crashed process once per instance,
        // before this one claims any.
        if !self.reconciled.load(Ordering::SeqCst) {
            let reconciled = arc.reconcile_interrupted_scheduled_tasks();
            if let Err(e) = &reconciled
                && e.is_busy()
            {
                report.errors.push(e.to_string());
                return;
            }
            self.reconciled.store(true, Ordering::SeqCst);
            match reconciled {
                Ok(ids) if !ids.is_empty() => {
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "reconciled_interrupted_tasks",
                            Level::Warn,
                            now_ms,
                        )
                        .attr("count", ids.len() as u64),
                    );
                }
                Ok(_) => {}
                Err(e) => report.errors.push(e.to_string()),
            }
            self.undo_quiet_hours(arc, now_ms, report);
        }
        let unreleased = std::mem::take(&mut *self.unreleased());
        for claimed in &unreleased {
            self.release(arc, claimed, report);
        }

        let tasks = match arc.list_scheduled_tasks() {
            Ok(tasks) => tasks,
            Err(e) => {
                report.errors.push(e.to_string());
                return;
            }
        };
        let mut due = 0;
        for task in &tasks {
            if task.status == "running"
                && let Err(e) = self.settle_handoff(arc, task, false, report)
            {
                report.errors.push(e.to_string());
            }
            if task.enabled
                && task.status == "active"
                && task.next_run_ms.is_some_and(|at| at <= now_ms)
            {
                due += 1;
            }
        }
        let waiting = self.held_up(due, now_ms);
        let held_up = waiting.is_some();
        self.waits(TASKS, waiting);
        if held_up {
            return;
        }

        // Every copy of the agent has its tasks: one of them runs each.
        let copies = self.daemon.copies();
        let max_runs = self.config.max_runs_per_tick.max(1);
        let mut runs = 0usize;
        // A task is claimed once a pass: one released because its session is busy is still due.
        let mut seen_task_ids: Vec<String> = Vec::new();
        while runs < max_runs {
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return;
            }
            // Asked again before each run: the one before may have taken a while.
            let mut skipped_task_ids = seen_task_ids.clone();
            let held = self.held_back(&tasks, now_ms);
            let left = copies.map_or(Ok(Vec::new()), |c| {
                c.take_in_tasks()?;
                c.tasks_to_leave(&held)
            });
            skipped_task_ids.extend(held);
            match left {
                Ok(ids) => skipped_task_ids.extend(ids),
                Err(e) => {
                    report.errors.push(e.to_string());
                    return;
                }
            }
            let claim_token = format!("sched-{now_ms}-{}", random_hex(&OsRng, 4));
            let mut claimed = match arc.claim_due_scheduled_task(
                now_ms,
                &claim_token,
                false,
                &skipped_task_ids,
            ) {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    report.errors.push(e.to_string());
                    break;
                }
            };

            let run_session = format!("scheduled:{}", claimed.task.id);
            let occurrence_ms = claimed.task.next_run_ms.unwrap_or(now_ms);
            let run_key = crate::heart::copies::task_run(&claimed.task.id, occurrence_ms);
            seen_task_ids.push(claimed.task.id.clone());
            // The previous daemon can still own the sender while the new one starts.
            if self.daemon.is_session_taken(&run_session) {
                self.leave_busy(arc, &claimed, now_ms, report);
                continue;
            }
            // A restart reclaimed this occurrence. Its message can still be queued even if
            // the scheduler stopped before saving the turn's receipt.
            match self.settle_handoff(arc, &claimed.task, true, report) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    report.errors.push(e.to_string());
                    self.release(arc, &claimed, report);
                    return;
                }
            }
            // One that watches a job is known on this machine alone.
            let returns = !claimed.task.one_shot
                && crate::heart::monitors::of(arc, &claimed.task.id).is_none();
            let given_up = match copies.filter(|_| returns) {
                Some(c) => c.give_up_old_runs(&run_session).unwrap_or_else(|e| {
                    report.errors.push(e.to_string());
                    Vec::new()
                }),
                None => Vec::new(),
            };
            if given_up.contains(&run_key)
                || copies.is_some_and(|c| c.ran(&run_key))
                || crate::senses::peers::already_heard(&self.daemon, &mut claimed.task)
            {
                let done = arc.complete_scheduled_task(&claimed.task.id, &claim_token, "completed");
                report.errors.extend(done.err().map(|e| e.to_string()));
                continue;
            }
            let Some(start) = start else {
                runs += usize::from(self.run_task(arc, claimed, now_ms, report));
                continue;
            };
            if let Err(e) = start(arc, &claimed, now_ms) {
                self.release(arc, &claimed, report);
                self.emit(
                    TelemetryEvent::new("scheduler", "run_not_started", Level::Warn, now_ms)
                        .attr("task_id", claimed.task.id.as_str())
                        .attr("error", e.to_string()),
                );
                report.errors.push(e.to_string());
                return;
            }
            runs += 1;
        }
    }

    /// A relay either sends the line, hears it in the chat's answer, or finishes without
    /// confirming it. The relay already wakes the agent about an omission or doubtful send;
    /// report that here rather than starting a competing retry.
    fn settle_handoff(
        &self,
        arc: &ArcStore,
        task: &ScheduledTask,
        reclaimed: bool,
        report: &mut TickReport,
    ) -> ouro_arc::Result<bool> {
        let (Some((sense, chat)), Some(due), Some(claim)) = (
            reminder_target(task),
            task.next_run_ms,
            task.claim_token.as_deref(),
        ) else {
            return Ok(false);
        };
        let run = crate::heart::copies::task_run(&task.id, due);
        // Do not sample the set of lines until the sender has stopped adding to it.
        if !reclaimed
            && self
                .daemon
                .is_session_taken(&format!("scheduled:{}", task.id))
        {
            return Ok(true);
        }
        if reclaimed && let Some(copies) = self.daemon.copies() {
            copies.recover_forwarded_reminder(&run)?;
        }
        let id = handed_receipt_id(&task.id, due);
        let saved = arc.get_record(KIND_HABIT_RECEIPTS, &id)?;
        // The worker writes this only after its last tool. Read it before sampling
        // delivery so the first line cannot settle a turn still handing over more.
        if !reclaimed && saved.is_none() {
            return Ok(false);
        }
        let Some(relay) = arc.reminder_handoffs(&run)?.outcome else {
            return Ok(false);
        };
        // Recovery can release an old sender after the hand-off receipt was saved.
        // Retire it before a later wake of the same monitor can resume it.
        arc.retire_recovered_sender(&run)?;
        if relay == ReminderRelay::Waiting && !reclaimed {
            return Ok(true);
        }
        let mut receipt: HabitReceipt = match saved {
            Some(_) if relay == ReminderRelay::Waiting => return Ok(true),
            Some(rec) => serde_json::from_value(rec.body)?,
            None => HabitReceipt::new(
                id,
                &task.id,
                "scheduled_task",
                task.last_run_ms.unwrap_or(due),
                "handed",
                0,
                WAITING_FOR_CHAT,
                false,
            ),
        };
        if relay == ReminderRelay::Waiting {
            arc.record_habit_receipt(&receipt)?;
            return Ok(true);
        }
        let delivered = relay == ReminderRelay::Delivered;
        let diagnostic = format!(
            "Reminder `{}` ({}) was handed to {sense} conversation `{chat}`, but its delivery \
             was not confirmed. Check that conversation before sending it again.",
            task.title, task.id
        );
        if delivered {
            receipt.outcome = "completed".into();
            receipt.summary = "The busy chat sent the reminder.".into();
        } else {
            receipt.outcome = "undelivered".into();
            receipt.summary = truncate_summary(&format!("Not delivered: {diagnostic}"));
        }
        if !arc.finish_handed_reminder(claim, &receipt)? {
            return Ok(true);
        }
        self.daemon.mark_snapshots_dirty();
        let now = self.daemon.clock().now_ms();
        if !delivered {
            self.emit(
                TelemetryEvent::new("scheduler", "reminder_delivery_failed", Level::Error, now)
                    .attr("task_id", task.id.as_str())
                    .attr("target_sense", sense)
                    .attr("conversation_id", chat)
                    .attr("diagnostic", diagnostic.as_str()),
            );
            report.errors.push(diagnostic);
        }
        self.publish_event(
            "scheduler_task_settled",
            json!({"task_id": task.id, "outcome": receipt.outcome, "delivered": delivered}),
            now,
        );
        Ok(true)
    }

    /// Puts back a claimed task whose own session is still in a turn, to be claimed again later.
    fn leave_busy(
        &self,
        arc: &ArcStore,
        claimed: &ClaimedScheduledTask,
        now_ms: u64,
        report: &mut TickReport,
    ) {
        self.release(arc, claimed, report);
        report.skipped_session_busy += 1;
        self.emit(
            TelemetryEvent::new("scheduler", "session_busy", Level::Debug, now_ms)
                .attr("task_id", claimed.task.id.as_str())
                .attr("session_id", format!("scheduled:{}", claimed.task.id)),
        );
    }

    fn unreleased(&self) -> std::sync::MutexGuard<'_, Vec<ClaimedScheduledTask>> {
        self.unreleased
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes a claimed task due again. One that can't be released now is on the next pass.
    fn release(&self, arc: &ArcStore, claimed: &ClaimedScheduledTask, report: &mut TickReport) {
        if let Err(e) = arc.release_scheduled_task_claim(claimed) {
            report.errors.push(e.to_string());
            self.unreleased().push(claimed.clone());
        }
    }

    fn unclosed(&self) -> std::sync::MutexGuard<'_, Vec<Closing>> {
        self.unclosed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_unclosed(&self, session: &str) -> bool {
        self.unclosed().iter().any(|c| c.session == session)
    }

    /// Does `write`, one of those that end the run in `session`. One that finds the store locked
    /// is tried again each pass, and so are the ones after it, in order. `None` when it wasn't
    /// done now.
    fn close<T>(
        &self,
        arc: &ArcStore,
        session: &str,
        report: &mut TickReport,
        write: impl Fn(&ArcStore) -> ouro_arc::Result<T> + Send + 'static,
    ) -> Option<T> {
        if !self.is_unclosed(session) {
            match write(arc) {
                Ok(done) => return Some(done),
                Err(e) => {
                    let error = e.to_string();
                    if !e.is_busy() {
                        report.errors.push(error);
                        return None;
                    }
                    let now_ms = self.daemon.clock().now_ms();
                    self.emit(
                        TelemetryEvent::new("scheduler", "run_not_closed", Level::Warn, now_ms)
                            .attr("session_id", session)
                            .attr("error", error.as_str()),
                    );
                    report.errors.push(error);
                }
            }
        }
        self.unclosed().push(Closing {
            session: session.to_string(),
            write: Box::new(move |arc| write(arc).map(|_| ())),
        });
        None
    }

    /// Closes the failed turn of a run in `session` that couldn't close itself.
    fn close_failed(
        &self,
        arc: &ArcStore,
        session: &str,
        key: &str,
        error: &str,
        report: &mut TickReport,
    ) {
        let (key, error) = (key.to_string(), error.to_string());
        self.close(arc, session, report, move |arc| {
            let turn = arc.turn_attempt(&key)?;
            if turn.is_some_and(|turn| turn.status == TurnStatus::Running) {
                arc.fail_turn(&key, &error, 0)?;
            }
            Ok(())
        });
    }

    /// Does the closing writes that found the store locked, until it's locked again.
    fn close_again(&self, report: &mut TickReport) {
        // Held throughout, so a run that is ending now can't get ahead of its own earlier write.
        let mut unclosed = self.unclosed();
        if unclosed.is_empty() {
            return;
        }
        let arc = match self.daemon.arc_store() {
            Ok(arc) => arc,
            Err(e) => {
                report.errors.push(e.to_string());
                return;
            }
        };
        while let Some(next) = unclosed.first() {
            match (next.write)(&arc) {
                Err(e) if e.is_busy() => {
                    report.errors.push(e.to_string());
                    return;
                }
                done => report.errors.extend(done.err().map(|e| e.to_string())),
            }
            unclosed.remove(0);
            self.daemon.mark_snapshots_dirty();
        }
    }

    /// Says that the run in `session` waits for a later pass, because its history was busy.
    fn put_off(&self, session: &str, error: &DaemonError, report: &mut TickReport) {
        let error = self.daemon.redactor().redact(&error.to_string());
        let now_ms = self.daemon.clock().now_ms();
        self.emit(
            TelemetryEvent::new("scheduler", "run_put_off", Level::Warn, now_ms)
                .attr("session_id", session)
                .attr("error", error.as_str()),
        );
        report.errors.push(error);
    }

    /// Runs the turn of a claimed task and settles the task by how it went. False when no turn
    /// ran: its session was busy and the claim was released, or it had nothing left to tell.
    fn run_task(
        &self,
        arc: &ArcStore,
        mut claimed: ClaimedScheduledTask,
        now_ms: u64,
        report: &mut TickReport,
    ) -> bool {
        let unanswered = claimed.task.id.starts_with(ouro_arc::UNANSWERED_WAKE);
        if unanswered {
            let (id, claim) = (&claimed.task.id, &claimed.claim_token);
            match self.daemon.unanswered_prompt(arc, id, claim) {
                Ok(Some(prompt)) => claimed.task.prompt = prompt,
                Ok(None) => return false,
                Err(e) => {
                    report.errors.push(e.to_string());
                    self.release(arc, &claimed, report);
                    return false;
                }
            }
        }
        // A peer that changed its key since the task was made is reached at its DID now.
        let root = self.daemon.bundle().root();
        let address = |conv: &str| BundleFriends::new(root).current_did(conv);
        if let Some(conv) = &mut claimed.task.target_conversation_id
            && let Some(now) = address(conv.trim())
        {
            *conv = now;
        }
        let run_session = format!("scheduled:{}", claimed.task.id);
        let occurrence_ms = claimed.task.next_run_ms.unwrap_or(now_ms);
        let target = reminder_target(&claimed.task)
            .map(|(sense, conv)| (sense.to_string(), conv.to_string()));
        let monitor = crate::heart::monitors::of(arc, &claimed.task.id);
        // Each wake of a monitor is delivered afresh: only its own runs count as attempts.
        let wake_ms = monitor
            .as_ref()
            .and_then(|m| m.wake.as_ref())
            .map_or(0, |w| w.at_ms);
        // So is each stretch of a handed-off job's work.
        let job = hand_off::of(arc, &claimed.task.id);
        let wake_ms = job.as_ref().map_or(wake_ms, |j| j.began_ms);
        let attempt = if target.is_some() || claimed.task.one_shot {
            reminder_attempt(arc, &claimed.task.id, wake_ms).unwrap_or_else(|e| {
                report.errors.push(e);
                MAX_REMINDER_ATTEMPTS
            })
        } else {
            1
        };
        // A guest's task reads only the chat it was made in.
        let shown = task_target_session(&claimed.task).filter(|chat| {
            !resolve_task_trust(&claimed.task).is_guest()
                || claimed.task.created_by_session.as_ref() == Some(chat)
        });
        let recent = shown.map(|chat| {
            let mut recent = recent_exchange_elsewhere(
                &self.daemon,
                &chat,
                resolve_task_trust(&claimed.task),
                now_ms,
            );
            let sense = claimed.task.target_sense.as_deref().unwrap_or_default();
            let host = self.daemon.sense_host();
            let copies = self.daemon.copies();
            if copies.is_some_and(|c| c.is_elsewhere(host.as_ref(), sense)) {
                recent.push_str(
                    "\nThat is only what this machine has. The chat is on another of your \
                         machines, so newer messages may be missing.",
                );
                if resolve_task_trust(&claimed.task) == Trust::Family {
                    recent.push_str(&format!(
                        " Read it with `peek_session` on `{chat}` before you write."
                    ));
                }
            }
            recent
        });
        let monitor = monitor
            .as_ref()
            .and_then(|m| {
                let wake = m.wake.as_ref()?;
                let mut said = crate::heart::monitors::wake_lines(m, wake, &claimed.task.id);
                if let Some(session) = &claimed.task.created_by_session {
                    said.push_str(&format!("It was started in session `{session}`.\n"));
                }
                Some(said)
            })
            .or_else(|| job.as_ref().map(|job| job.answers(&claimed.task.id)))
            .unwrap_or_default();
        let prompt = build_scheduled_task_prompt(
            &claimed.task,
            now_ms,
            attempt,
            recent.as_deref(),
            &monitor,
        );
        let mut req = TurnRequest::new(&run_session, &prompt);
        req.lane = scheduler_lane(&self.daemon);
        req.trust = resolve_task_trust(&claimed.task);
        req.transport = Some("scheduler".into());
        req.clean_context = claimed.task.id.starts_with("refusal-");
        req.expects_result = job.is_some();
        let key = occurrence_key(arc, &run_session, occurrence_ms);
        req.inbound_key = Some(key.clone());

        let mut no_model = false;
        // What a handed-off job wrote, whole: its receipt keeps only the start.
        let mut wrote = None;
        let mut failed = None;
        let mut no_result = false;
        let mut blocked = false;
        // Its turn has ended, so its receipt closes it. One still in progress isn't over.
        let mut finished = false;
        let (mut outcome_str, steps, mut summary, paid_turn, delivered, waiting_on) = match self
            .daemon
            .try_run_scheduled_turn_arc(&req, self.lanes.executor(req.lane))
        {
            Ok(Some(r)) => {
                finished = r.status != "in_progress";
                let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                blocked = r.blocked;
                let paid = report_is_paid_turn(&r);
                if job.is_some() && r.status != "duplicate" {
                    wrote = Some(self.daemon.redactor().redact(&r.text));
                }
                let waiting_on = r
                    .approval
                    .as_ref()
                    .and_then(|a| a.get("tool"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if r.status == "completed" {
                    let task = claimed.task.clone();
                    self.close(arc, &run_session, report, move |arc| {
                        crate::senses::peers::wake_finished(arc, &task)
                    });
                }
                // The daemon stopped after the turn finished and before the task was settled.
                let status = match r.status.as_str() {
                    "duplicate" => "completed".into(),
                    _ => r.status,
                };
                (status, r.steps, summary, paid, r.delivered, waiting_on)
            }
            // Invariant 4: the run's own session is still in a turn.
            Ok(None) => {
                self.leave_busy(arc, &claimed, now_ms, report);
                return false;
            }
            Err(e @ DaemonError::HistoryBusy { .. }) => {
                self.put_off(&run_session, &e, report);
                self.release(arc, &claimed, report);
                return false;
            }
            Err(e) => {
                no_result = matches!(&e, DaemonError::Turn(TurnError::NoResult(_)));
                let err_msg = self.daemon.redactor().redact(&e.to_string());
                report.errors.push(err_msg.clone());
                self.close_failed(arc, &run_session, &key, &err_msg, report);
                failed = Some(err_msg.clone());
                no_model = matches!(
                    &e, DaemonError::Turn(TurnError::Model(why)) if why.fails_over()
                ) && target.is_none()
                    && claimed.task.one_shot;
                // A turn that failed keeps the steps it finished, a delivery among them.
                let delivered = if target.is_some() {
                    self.daemon.saved_turn_deliveries(&run_session, &key)
                } else {
                    Vec::new()
                };
                (
                    "failed".to_string(),
                    0,
                    truncate_summary(&err_msg),
                    false,
                    delivered,
                    None,
                )
            }
        };

        let finished_ms = self.daemon.clock().now_ms();
        let run = crate::heart::copies::task_run(&claimed.task.id, occurrence_ms);
        let handed = if target.is_some() {
            let relays = self
                .daemon
                .copies()
                .map_or(Ok(()), |copies| copies.recover_forwarded_reminder(&run))
                .and_then(|()| arc.reminder_handoffs(&run));
            match relays {
                Ok(relays) => relays.outcome.is_some(),
                Err(e) => {
                    report.errors.push(e.to_string());
                    self.release(arc, &claimed, report);
                    return true;
                }
            }
        } else {
            false
        };
        let verdict = target.as_ref().map(|(sense, conv)| {
            // The turn may still name it by the DID its notes hold.
            let there = |d: &Delivered| {
                d.is_to(sense, conv)
                    || address(&d.conversation_id)
                        .is_some_and(|now| d.sense == *sense && now == *conv)
            };
            if !handed && delivered.iter().any(there) {
                return ReminderVerdict::Delivered;
            }
            let current = arc
                .get_scheduled_task(&claimed.task.id)
                .ok()
                .flatten()
                .map(|rec| rec.body);
            let still_claimed = current.as_ref().is_some_and(|t| {
                t.status == "running"
                    && t.claim_token.as_deref() == Some(claimed.claim_token.as_str())
            });
            if !still_claimed {
                let status = current.map_or_else(|| "deleted".to_string(), |t| t.status);
                return ReminderVerdict::Skipped(status);
            }
            if handed {
                return ReminderVerdict::Handed;
            }
            if outcome_str == "refused" {
                return ReminderVerdict::Undelivered {
                    why: "the model refused the turn".into(),
                    diagnostic:
                        "The model refused this reminder. Check what is still owed. Don't retry it."
                            .into(),
                };
            }
            // As the store has it, for a daemon that stopped before it settled the task.
            let rested = arc.get_side_effect(&format!("rest:{key}")).ok().flatten();
            if let Some(choice) = rested.and_then(|r| r.receipt) {
                let reason = choice["reason"].as_str().unwrap_or_default();
                return ReminderVerdict::Rested(reason.to_string());
            }
            let why = match (&waiting_on, outcome_str.as_str()) {
                (Some(tool), _) => format!("it is waiting for approval to run `{tool}`"),
                (None, "failed") => format!("the turn failed: {summary}"),
                (None, "completed") => {
                    "the turn ended without a successful `send_message`".to_string()
                }
                (None, other) => {
                    format!("the turn ended `{other}` without a successful `send_message`")
                }
            };
            let backoff = usize::try_from(attempt.saturating_sub(1))
                .ok()
                .and_then(|i| REMINDER_RETRY_BACKOFF_MS.get(i));
            match backoff {
                Some(wait_ms) if waiting_on.is_none() && attempt < MAX_REMINDER_ATTEMPTS => {
                    ReminderVerdict::Retry {
                        at_ms: finished_ms.saturating_add(*wait_ms),
                        why,
                    }
                }
                _ => {
                    let title = &claimed.task.title;
                    let id = &claimed.task.id;
                    // A turn held for approval isn't run again: approving it may still send.
                    let diagnostic = if waiting_on.is_some() {
                        let asked = match crate::heart::asks::chat_of(arc, &claimed.task) {
                            Some((sense, chat)) => format!(
                                "The question goes to {sense} conversation `{chat}`, which made \
                                 it, and it goes on once answered there or with"
                            ),
                            None => "Decide it with".into(),
                        };
                        format!(
                            "Reminder `{title}` ({id}) was not delivered to {sense} \
                             conversation `{conv}`: {why}. {asked} `ouro-v2 \
                             approvals`; the reminder will not run again on its own."
                        )
                    } else {
                        format!(
                            "Reminder `{title}` ({id}) was not delivered to {sense} \
                             conversation `{conv}` after {attempt} attempt(s): {why}. Check \
                             the `{sense}` sense with `ouro-v2 senses`, then schedule the \
                             reminder again with `schedule_task`."
                        )
                    };
                    ReminderVerdict::Undelivered { why, diagnostic }
                }
            }
        });

        // A reminder's state follows its delivery, not just how the turn ended.
        let task_outcome = match verdict {
            Some(ReminderVerdict::Delivered) => "completed".to_string(),
            Some(ReminderVerdict::Rested(_)) => "rested".to_string(),
            _ => outcome_str.clone(),
        };
        if let Some(ReminderVerdict::Retry { why, .. } | ReminderVerdict::Undelivered { why, .. }) =
            &verdict
        {
            if outcome_str == "completed" {
                outcome_str = "undelivered".into();
            }
            summary = truncate_summary(&format!("Not delivered: {why}."));
        }
        if let Some(ReminderVerdict::Rested(reason)) = &verdict {
            outcome_str = "rested".into();
            let why = Some(reason.as_str()).filter(|why| !why.is_empty());
            summary = truncate_summary(&format!("Not sent: {}", why.unwrap_or("no reason given")));
        }

        let out_wait_ms = no_model.then(|| wait_for_a_model(arc, &claimed.task.id));
        if no_model {
            outcome_str = NO_MODEL.into();
        }
        let receipt_id = if matches!(verdict, Some(ReminderVerdict::Handed)) {
            outcome_str = "handed".into();
            summary = WAITING_FOR_CHAT.into();
            handed_receipt_id(&claimed.task.id, occurrence_ms)
        } else {
            format!(
                "rcpt-{}-{finished_ms}-{}",
                claimed.task.id,
                random_hex(&OsRng, 4)
            )
        };
        let receipt = HabitReceipt::new(
            receipt_id,
            claimed.task.id.clone(),
            "scheduled_task",
            finished_ms,
            outcome_str.clone(),
            steps,
            summary,
            paid_turn,
        );
        if handed {
            if let Err(e) = arc.record_scheduled_receipt(&key, &receipt, finished) {
                report.errors.push(e.to_string());
                self.release(arc, &claimed, report);
            }
        } else {
            let key = key.clone();
            self.close(arc, &run_session, report, move |arc| {
                arc.record_scheduled_receipt(&key, &receipt, finished)
            });
        }
        let (id, claim) = (claimed.task.id.clone(), claimed.claim_token.clone());
        let (target_sense, target_conv) = target.clone().unwrap_or_default();
        let mut retry_at_ms = None;
        let mut diagnostic = None;
        match &verdict {
            Some(ReminderVerdict::Handed) => {}
            Some(ReminderVerdict::Skipped(status)) => {
                self.emit(
                    TelemetryEvent::new("scheduler", "reminder_skipped", Level::Info, finished_ms)
                        .attr("task_id", claimed.task.id.as_str())
                        .attr("attempt", attempt)
                        .attr("status", status.as_str()),
                );
            }
            Some(ReminderVerdict::Retry { at_ms, why }) => {
                let again = *at_ms;
                match self.close(arc, &run_session, report, move |arc| {
                    arc.retry_scheduled_task(&id, &claim, again)
                }) {
                    // Cancelled between the check and the retry: nothing left to run.
                    Some(false) => {}
                    _ => {
                        retry_at_ms = Some(*at_ms);
                        self.emit(
                            TelemetryEvent::new(
                                "scheduler",
                                "reminder_delivery_unverified",
                                Level::Warn,
                                finished_ms,
                            )
                            .attr("task_id", claimed.task.id.as_str())
                            .attr("attempt", attempt)
                            .attr("max_attempts", MAX_REMINDER_ATTEMPTS)
                            .attr("outcome", outcome_str.as_str())
                            .attr("target_sense", target_sense.as_str())
                            .attr("conversation_id", target_conv.as_str())
                            .attr("reason", why.as_str())
                            .attr("retry_at_ms", *at_ms),
                        );
                    }
                }
            }
            Some(ReminderVerdict::Undelivered {
                diagnostic: text, ..
            }) => {
                self.close(arc, &run_session, report, move |arc| {
                    arc.complete_scheduled_task(&id, &claim, "undelivered")
                });
                self.emit(
                    TelemetryEvent::new(
                        "scheduler",
                        "reminder_delivery_failed",
                        Level::Error,
                        finished_ms,
                    )
                    .attr("task_id", claimed.task.id.as_str())
                    .attr("attempt", attempt)
                    .attr("max_attempts", MAX_REMINDER_ATTEMPTS)
                    .attr("outcome", outcome_str.as_str())
                    .attr("target_sense", target_sense.as_str())
                    .attr("conversation_id", target_conv.as_str())
                    .attr("diagnostic", text.as_str()),
                );
                report.errors.push(text.clone());
                diagnostic = Some(text.clone());
            }
            None | Some(ReminderVerdict::Delivered | ReminderVerdict::Rested(_)) => {
                // A task that runs once and tells no one gets the retries a reminder gets, and
                // waits out a model that can't answer: its line reaches no one else.
                let again = (task_outcome == "failed" && claimed.task.one_shot && !no_result)
                    .then(|| REMINDER_RETRY_BACKOFF_MS.get(attempt as usize - 1))
                    .flatten()
                    .copied();
                let again = out_wait_ms
                    .or(again)
                    .map(|wait_ms| finished_ms.saturating_add(wait_ms));
                if let Some(job) = job {
                    let stopped = match (failed, waiting_on, outcome_str.as_str()) {
                        (Some(why), ..) => Some(why),
                        (_, Some(tool), _) => Some(format!(
                            "it waits for approval to run `{tool}`; once that is decided, tell it to go on"
                        )),
                        (_, _, "completed") => None,
                        (_, _, other) => Some(format!("its turn ended `{other}`")),
                    };
                    let went = Went {
                        key: key.clone(),
                        text: wrote,
                        stopped,
                        again: again.is_some(),
                    };
                    let id = id.clone();
                    let told = self.close(arc, &run_session, report, move |arc| {
                        hand_off::went(arc, &id, &job, went.clone())
                    });
                    report
                        .errors
                        .extend(told.and_then(std::result::Result::err));
                }
                let daemon = Arc::clone(&self.daemon);
                let stopped = blocked || outcome_str == "cancelled";
                self.close(arc, &run_session, report, move |arc| match again {
                    Some(at_ms) => arc.retry_scheduled_task(&id, &claim, at_ms).map(|_| ()),
                    None if unanswered => daemon.unanswered_told(arc, &key, &id, &claim, stopped),
                    None => arc
                        .complete_scheduled_task(&id, &claim, &task_outcome)
                        .map(|_| ()),
                });
                retry_at_ms = again;
            }
        }
        self.daemon.mark_snapshots_dirty();
        let delivered_to_target = verdict
            .as_ref()
            .filter(|_| !handed)
            .map(|v| matches!(v, ReminderVerdict::Delivered));
        let mut ran =
            TelemetryEvent::new("scheduler", "scheduled_task_ran", Level::Info, finished_ms)
                .attr("task_id", claimed.task.id.as_str())
                .attr("one_shot", claimed.task.one_shot)
                .attr("outcome", outcome_str.as_str())
                .attr("steps", steps);
        if let Some(delivered) = delivered_to_target {
            ran = ran.attr("delivered", delivered).attr("attempt", attempt);
        }
        self.emit(ran);
        self.publish_event(
            "scheduler_task_ran",
            json!({
                "task_id": claimed.task.id,
                "title": claimed.task.title,
                "outcome": outcome_str,
                "steps": steps,
                "one_shot": claimed.task.one_shot,
                "delivered": delivered_to_target,
                "attempt": target.as_ref().map(|_| attempt),
                "retry_at_ms": retry_at_ms,
                "diagnostic": diagnostic,
            }),
            finished_ms,
        );
        report.tasks_ran.push(claimed.task.id);
        true
    }

    /// Runs the due habits. Set when they wait for a credential instead ([`Self::held_up`]).
    fn run_habits(
        &self,
        arc: &ArcStore,
        now_ms: u64,
        start: Option<StartHabit>,
        report: &mut TickReport,
    ) -> Option<CredentialWait> {
        let (mut waiting, mut held) = (None, 0);
        // Every copy of the agent has the same habits: one of them runs each.
        let copies = self.daemon.copies();
        let max_runs = self.config.max_runs_per_tick.max(1);
        let remaining = Arc::new(AtomicUsize::new(max_runs));
        let mut started_any = false;
        let habit_records = match arc.list(KIND_HABITS) {
            Ok(list) => list,
            Err(e) => {
                report.errors.push(e.to_string());
                return None;
            }
        };

        for rec in habit_records {
            if remaining.load(Ordering::SeqCst) == 0 {
                break;
            }
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return None;
            }
            let due = arc.habit_due(&rec, now_ms);
            if due.invalid_cadence {
                self.emit(
                    TelemetryEvent::new("scheduler", "habit_schedule_invalid", Level::Warn, now_ms)
                        .attr("habit_id", rec.id.as_str())
                        .attr("schedule", due.cadence.as_deref().unwrap_or("")),
                );
            }
            let held_back =
                || (self.daemon.habits_after_person.lock()).unwrap_or_else(PoisonError::into_inner);
            let Some(due_ms) = due.next_ms.filter(|at| *at <= now_ms) else {
                held_back().remove(&rec.id);
                continue;
            };
            // A habit's first run doesn't wait.
            let after_person =
                due.last_ms.is_some() && !late_enough(due_ms, now_ms) && self.person_first();
            if after_person {
                held_back().insert(rec.id.clone());
                continue;
            }
            let Some(mut run) = HabitRun::reserve(&self.daemon, &rec.id) else {
                continue;
            };
            if arc
                .habit_due(&rec, now_ms)
                .next_ms
                .is_none_or(|at| at > now_ms)
            {
                continue;
            }
            if let Some(wait) = self.held_up(held + 1, now_ms) {
                held += 1;
                waiting = Some(wait);
                continue;
            }
            let trust = match resolve_habit_trust(&rec.body) {
                Ok(trust) => trust,
                Err(reason) => {
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "habit_trust_invalid",
                            Level::Warn,
                            now_ms,
                        )
                        .attr("habit_id", rec.id.as_str())
                        .attr("reason", reason.as_str()),
                    );
                    continue;
                }
            };

            let run_session = format!("habit:{}", rec.id);
            // Its last run is over, but the store doesn't say so yet.
            if self.is_unclosed(&run_session) {
                continue;
            }
            if self.daemon.is_session_taken(&run_session) {
                report.skipped_session_busy += 1;
                self.emit(
                    TelemetryEvent::new("scheduler", "session_busy", Level::Debug, now_ms)
                        .attr("habit_id", rec.id.as_str())
                        .attr("session_id", run_session.as_str()),
                );
                continue;
            }
            // A run earlier in this tick can take minutes, and the habit may have been paused,
            // edited or removed on disk meanwhile: run it only as it still stands, and leave a
            // changed one for the next tick to judge afresh.
            if started_any && !self.habit_unchanged_since_listed(arc, &rec) {
                self.emit(
                    TelemetryEvent::new(
                        "scheduler",
                        "habit_changed_since_listed",
                        Level::Debug,
                        now_ms,
                    )
                    .attr("habit_id", rec.id.as_str()),
                );
                continue;
            }

            // Every copy of the agent has the same habits: one of them runs each.
            let mut given_up = Vec::new();
            if let Some(copies) = copies {
                let home = rec.body["frontmatter"]["machine"].as_str();
                if !copies.runs_habit(&rec.id, home) {
                    continue;
                }
                run.owns_copy = true;
                // Asking may have brought word that another copy just ran it.
                let due = arc.habit_due(&rec, now_ms).next_ms;
                if due.is_none_or(|at| at > now_ms) {
                    continue;
                }
                given_up = copies.give_up_old_runs(&run_session).unwrap_or_else(|e| {
                    report.errors.push(e.to_string());
                    given_up
                });
            }

            let mut req = build_habit_prompt(&rec, due.rhythm().as_deref(), now_ms, trust);
            let mut inbound_key = occurrence_key(arc, &run_session, due_ms);
            if given_up.contains(&inbound_key) {
                // With no receipt of it, the habit is still due when that run was: this is the
                // next one.
                inbound_key = format!("{run_session}:{now_ms}");
            }
            req.lane = scheduler_lane(&self.daemon);
            req.inbound_key = Some(inbound_key);
            self.habit_stage(&rec.id, "its worker to start the turn");
            if !admit_habit_run(&remaining) {
                break;
            }
            if let Some(start) = start {
                if let Err(e) = start(arc, &rec, &req, run, Arc::clone(&remaining)) {
                    self.emit(
                        TelemetryEvent::new("scheduler", "habit_not_started", Level::Warn, now_ms)
                            .attr("habit_id", rec.id.as_str())
                            .attr("error", e.to_string()),
                    );
                    report.errors.push(e.to_string());
                    break;
                }
                started_any = true;
            } else {
                started_any |= self.run_habit(arc, &rec, &req, &remaining, report) > 0;
            }
        }
        waiting
    }

    fn run_habit(
        &self,
        arc: &ArcStore,
        rec: &Record,
        req: &TurnRequest,
        remaining: &AtomicUsize,
        report: &mut TickReport,
    ) -> usize {
        if self.daemon.is_paused()
            || self.daemon.stopping.is_cancelled()
            || !self.habit_unchanged_since_listed(arc, rec)
            || arc
                .habit_due(rec, self.daemon.clock().now_ms())
                .next_ms
                .is_none_or(|at| at > self.daemon.clock().now_ms())
        {
            remaining.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        self.habit_stage(&rec.id, "its habit turn to start");
        let Some(completed) = self.run_habit_turn(arc, rec, req, report) else {
            remaining.fetch_add(1, Ordering::SeqCst);
            return 0;
        };
        if rec.id == "heartbeat"
            && completed
            && req.trust == Trust::Family
            && self.habit_unchanged_since_listed(arc, rec)
            && !self.daemon.is_paused()
            && scheduler_lane(&self.daemon) == LaneName::Inner
        {
            self.habit_stage(&rec.id, "the previous heartbeat's followup to finish");
            match crate::proprioception::inner::fix::dispatch(
                &self.daemon,
                arc,
                self.lanes.executor(LaneName::Inner),
                || admit_habit_run(remaining),
            ) {
                Ok(true) => return 2,
                Ok(false) => {}
                Err(e) => report
                    .errors
                    .push(self.daemon.redactor().redact(&e.to_string())),
            }
        }
        1
    }

    fn habit_stage(&self, id: &str, stage: &'static str) {
        if let Some(current) = self
            .daemon
            .habit_runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(id)
        {
            *current = stage;
        }
    }

    /// Runs one habit turn in `habit:<habit_id>` and records its receipt. `None` when the
    /// session turned out busy; otherwise whether the turn completed.
    fn run_habit_turn(
        &self,
        arc: &ArcStore,
        rec: &Record,
        req: &TurnRequest,
        report: &mut TickReport,
    ) -> Option<bool> {
        let habit_id = rec.id.as_str();
        let key = req.inbound_key.as_deref().unwrap_or_default();
        let title = rec.body["title"].as_str().unwrap_or(habit_id);

        let mut finished = false;
        let (outcome_str, steps, summary, paid_turn) = match self
            .daemon
            .try_run_scheduled_turn_arc(req, self.lanes.executor(req.lane))
        {
            Ok(Some(r)) => {
                finished = r.status != "in_progress";
                let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                let paid = report_is_paid_turn(&r);
                (r.status, r.steps, summary, paid)
            }
            Ok(None) => {
                report.skipped_session_busy += 1;
                return None;
            }
            Err(e @ DaemonError::HistoryBusy { .. }) => {
                self.put_off(&req.session, &e, report);
                return None;
            }
            Err(e) => {
                let err_msg = self.daemon.redactor().redact(&e.to_string());
                report.errors.push(err_msg.clone());
                self.close_failed(arc, &req.session, key, &err_msg, report);
                ("failed".to_string(), 0, truncate_summary(&err_msg), false)
            }
        };

        let finished_ms = self.daemon.clock().now_ms();
        let receipt = HabitReceipt::new(
            format!("rcpt-{habit_id}-{finished_ms}-{}", random_hex(&OsRng, 4)),
            habit_id.to_string(),
            "habit",
            finished_ms,
            outcome_str.clone(),
            steps,
            summary,
            paid_turn,
        );
        let key = key.to_string();
        self.close(arc, &req.session, report, move |arc| {
            arc.record_habit_run(&key, &receipt, finished)
        });
        self.daemon.mark_snapshots_dirty();
        self.emit(
            TelemetryEvent::new("scheduler", "habit_ran", Level::Info, finished_ms)
                .attr("habit_id", habit_id)
                .attr("outcome", outcome_str.as_str())
                .attr("steps", steps),
        );
        self.publish_event(
            "scheduler_habit_ran",
            json!({
                "habit_id": habit_id,
                "title": title,
                "outcome": outcome_str,
                "steps": steps,
            }),
            finished_ms,
        );
        report.habits_ran.push(habit_id.to_string());
        Some(outcome_str == "completed" && steps > 0)
    }

    /// Spawns the scheduler on a dedicated background thread (`"ouro-scheduler"`) and returns a
    /// [`SchedulerHandle`] that stops and joins the thread cleanly on [`SchedulerHandle::stop`]
    /// or [`Drop`].
    pub fn spawn(self) -> SchedulerHandle {
        let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_pair = Arc::clone(&stop_pair);
        crate::senses::events::spawn_relay(Arc::clone(&self.daemon), Arc::clone(&stop_pair));
        crate::senses::events::spawn_tailscale(Arc::clone(&self.daemon), Arc::clone(&stop_pair));
        crate::senses::peers::spawn(Arc::clone(&self.daemon), Arc::clone(&stop_pair));
        let interval = self.config.tick_interval.max(Duration::from_millis(1));
        self.daemon.scheduler_tick_ms.store(
            u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        let run_on_start = self.config.run_on_start;
        let thread = std::thread::Builder::new()
            .name("ouro-scheduler".into())
            .spawn(move || {
                let (lock, cvar) = &*bg_pair;
                // Waits up to `time`, or until `woken` or stopped; false once stopped.
                let wait = |time: Duration, woken: &AtomicBool| {
                    let stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (stopped, _) = cvar
                        .wait_timeout_while(stopped, time, |stopped| {
                            !*stopped && !woken.swap(false, Ordering::SeqCst)
                        })
                        .unwrap_or_else(PoisonError::into_inner);
                    !*stopped
                };
                let (kicked, never) = (AtomicBool::new(run_on_start), AtomicBool::new(false));
                let this = &self;
                std::thread::scope(|threads| {
                    // Job monitors are read every second on a thread of their own, so a slow pass
                    // doesn't hold them up, and one that fires has its task claimed at once.
                    threads.spawn(|| {
                        while wait(interval.min(MONITOR_SCAN_INTERVAL), &never) {
                            // Each on a thread of its own: one goes on for as long as its turn.
                            for (arc, due) in this.asks_due() {
                                let id = due.id().to_string();
                                let started = std::thread::Builder::new()
                                    .name("ouro-job-ask".into())
                                    .spawn_scoped(threads, move || {
                                        this.asks.work(&this.daemon, &arc, &this.lanes, &due);
                                    });
                                if started.is_err() {
                                    this.asks.leave(&id);
                                }
                            }
                            let now_ms = self.daemon.clock().now_ms();
                            let fired = crate::heart::monitors::scan(&self.daemon, now_ms).fired;
                            // A task that waited for a person's turn doesn't wait for the next tick too.
                            let again = self.held_back.load(Ordering::SeqCst)
                                && !self.person_first()
                                && self.held_back.swap(false, Ordering::SeqCst);
                            if !fired.is_empty() || again {
                                let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
                                kicked.store(true, Ordering::SeqCst);
                                cvar.notify_all();
                            }
                        }
                    });
                    // Habits have a thread of their own too: wakes that follow one another all
                    // day never make the heartbeat wait its turn behind them.
                    threads.spawn(|| {
                        let start = AtomicBool::new(run_on_start);
                        let start_habit =
                            |arc: &ArcStore,
                             rec: &Record,
                             req: &TurnRequest,
                             run: HabitRun,
                             remaining: Arc<AtomicUsize>| {
                                let (arc, rec, req) = (arc.clone(), rec.clone(), req.clone());
                                let bg_pair = Arc::clone(&bg_pair);
                                std::thread::Builder::new()
                                    .name("ouro-habit-run".into())
                                    .spawn_scoped(threads, move || {
                                        let _run = run;
                                        let stopped = *bg_pair
                                            .0
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner);
                                        if !stopped {
                                            this.run_habit(
                                                &arc,
                                                &rec,
                                                &req,
                                                &remaining,
                                                &mut TickReport::default(),
                                            );
                                        }
                                    })
                                    .map(|_| ())
                            };
                        while wait(interval, &start) {
                            self.tick_habits(Some(&start_habit), &mut TickReport::default());
                        }
                    });
                    // This thread alone claims tasks, and each turn it starts gets its own, so a
                    // long one holds up no other. Stopping waits for the turns still going.
                    let start = |arc: &ArcStore, claimed: &ClaimedScheduledTask, now_ms: u64| {
                        let (arc, claimed) = (arc.clone(), claimed.clone());
                        std::thread::Builder::new()
                            .name("ouro-task-run".into())
                            .spawn_scoped(threads, move || {
                                this.run_task(&arc, claimed, now_ms, &mut TickReport::default());
                            })
                            .map(|_| ())
                    };
                    let ticked =
                        || TICKED_MS.store(this.daemon.clock().now_ms(), Ordering::Relaxed);
                    ticked();
                    while wait(interval, &kicked) {
                        this.tick_tasks(Some(&start));
                        ticked();
                    }
                });
                // The last runs have ended: a restart would forget what they couldn't write.
                self.close_again(&mut TickReport::default());
            })
            .ok();

        SchedulerHandle {
            stop_pair,
            thread: Mutex::new(thread),
        }
    }
}

/// Clean shutdown handle for a running [`BackgroundScheduler`] thread.
pub struct SchedulerHandle {
    stop_pair: Arc<(Mutex<bool>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SchedulerHandle {
    /// Signals the background scheduler thread to stop immediately and joins it.
    pub fn stop(&self) {
        let (lock, cvar) = &*self.stop_pair;
        {
            let mut stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *stopped = true;
            cvar.notify_all();
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    pub fn is_stopped(&self) -> bool {
        let (lock, _) = &*self.stop_pair;
        *lock.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for SchedulerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Live [`HabitRunner`] attached by `Daemon::ensure_state` using `Weak` handles to avoid `Arc`
/// cycles with `SharedState`.
pub(crate) struct LiveHabitRunner {
    /// The daemon's own, so a habit runs on the bundle as it is now.
    pub(crate) versions: Arc<crate::BundleVersion>,
    pub(crate) instructions: Arc<str>,
    pub(crate) store: Arc<ArcStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) redactor: Arc<SecretRedactor>,
    pub(crate) sink: Arc<crate::nerves::surface_usage::LedgerSink>,
    pub(crate) policy: PolicyEngine,
    pub(crate) session_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub(crate) lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    pub(crate) base_tools: Weak<dyn ToolExecutor>,
    pub(crate) exporter: Weak<DebouncedSnapshotExporter>,
    pub(crate) steering: Arc<crate::proprioception::steering::Steering>,
    pub(crate) copies: crate::hands::tools::CopiesSlot,
    /// `None` when the daemon runs on tools of its caller's.
    pub(crate) files: Option<ouro_hands::Place>,
}

impl LiveHabitRunner {
    fn lock_for(&self, session: &str) -> Arc<Mutex<()>> {
        crate::lock_for_session(&self.session_locks, session)
    }

    fn history_path(&self, session: &str) -> PathBuf {
        let bundle = &self.versions.latest().bundle;
        bundle
            .root()
            .join("state")
            .join("sessions")
            .join(format!("{}.history.json", sanitize(session)))
    }
}

impl HabitRunner for LiveHabitRunner {
    fn run_habit_now(&self, habit_id: &str) -> std::result::Result<HabitRunOutcome, String> {
        let version = self.versions.latest();
        let bundle = &version.bundle;
        let rec = self
            .store
            .get_record(KIND_HABITS, habit_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("habit `{habit_id}` not found in synced habits"))?;
        let trust = manual_habit_trust(&rec)?;

        let lane = if bundle.agent.inner.is_complete() {
            LaneName::Inner
        } else {
            LaneName::Outward
        };
        let lane_cfg = bundle.agent.lane(lane);
        let model_name = lane_cfg
            .model
            .clone()
            .ok_or_else(|| format!("lane `{}` has no configured model", lane.as_str()))?;
        let model = self
            .lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|lanes| lanes.executor(lane))
            .or_else(|| {
                (lane_cfg.provider.as_deref() == Some(SYNTHETIC_PROVIDER))
                    .then(|| Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>)
            })
            .ok_or_else(|| {
                format!("no live model executor is attached to run habit `{habit_id}`")
            })?;
        let tools = self
            .base_tools
            .upgrade()
            .ok_or_else(|| "daemon toolset is no longer active".to_string())?;
        let tools = self.versions.live_tools(tools, &self.sink, &self.clock);

        let session = format!("habit:{habit_id}");
        let tools = match &self.files {
            Some(files) => writing_for(Some(ouro_arc::HabitOrigin::SelfMade), files, tools),
            None => tools,
        };
        let rest = crate::rest::Rest::local(
            self.store.clone(),
            self.clock.clone(),
            self.redactor.clone(),
            format!("habit-manual:{habit_id}:{}", random_hex(&OsRng, 12)),
        );
        let tools: Arc<dyn ToolExecutor> = Arc::new(ouro_hands::CompositeTools::new(vec![
            Arc::new(rest),
            Arc::new(crate::hands::set_effort::EffortTool::new(
                lane_cfg.provider.as_deref(),
                &model_name,
                lane_cfg.effort,
            )),
            tools,
        ]));
        let lock = self.lock_for(&session);
        let Ok(_guard) = lock.try_lock() else {
            return Err(format!("habit `{habit_id}` is already running"));
        };

        // What other sessions told this one while it was idle.
        if let Err(error) =
            crate::outbound_record::drain_pending_with_store(bundle.root(), &self.store, &session)
        {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "outbound_record_failed",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", session.as_str())
                .attr("error", error.to_string()),
            );
        }
        let hist_path = self.history_path(&session);
        let loaded = load_session_history_authoritative(&self.store, &session, bundle.root())?;
        let mut history: Vec<Message> = loaded.messages;
        let unseen = crate::TrimNotice::unseen(&mut history, trust);
        let own = history.len();
        let history_gen = std::cell::Cell::new(loaded.generation);

        let hooks = match std::fs::read_to_string(bundle.root().join("hooks.json")) {
            Ok(text) => {
                Hooks::from_json(&text, Arc::clone(&self.redactor)).map_err(|e| e.to_string())?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Hooks::empty(),
            Err(e) => return Err(format!("cannot read hooks.json: {e}")),
        };

        let now_ms = self.clock.now_ms();
        let cadence = self.store.habit_due(&rec, now_ms).rhythm();
        let mut req = build_habit_prompt(&rec, cadence.as_deref(), now_ms, trust);
        let prompt = std::mem::take(&mut req.message);

        let mut cfg = TurnConfig::new(&bundle.agent.name, &session, lane.as_str(), &model_name);
        cfg.trust = trust;
        cfg.rest_enabled = true;
        if let Some(mt) = lane_cfg.max_tokens {
            cfg.max_tokens = mt;
        }
        cfg.effort = lane_cfg.effort;
        cfg.thinking = lane_cfg.thinking.clone();

        let budget = crate::context_budget(&model_name, cfg.max_tokens, &bundle.agent.context);
        let mut evidence = format!(
            "time_utc: {}\nsense: habit\ntrust: {}",
            format_utc_iso8601(now_ms),
            format_trust(trust)
        );
        if let Some(line) = req.habit_evidence(&self.redactor) {
            crate::push_line(&mut evidence, &line);
        }
        let view = crate::proprioception::now_board::View {
            arc: &self.store,
            copies: self.copies.get().map(Arc::as_ref),
            bundle_root: bundle.root(),
            steering: &self.steering,
            session: &session,
            friend_id: None,
            whole: trust == Trust::Family,
            hours: bundle.agent.context.now_board_hours,
        };
        let limits = crate::proprioception::limits::told(&view, "", now_ms, &self.redactor);
        crate::push_line(&mut evidence, &limits.unwrap_or_default());
        for text in crate::proprioception::inner::shared_now(
            &view,
            (lane == LaneName::Inner && !trust.is_guest()).then_some(model.as_ref()),
            now_ms,
        ) {
            crate::push_line(&mut evidence, &self.redactor.redact_elsewhere(&text));
        }
        let instructions = crate::instructions_for(&self.instructions, trust);
        let instructions = crate::with_skills(instructions, &version.extensions.skills);
        let prompt_input = ouro_mind::PromptInput::new(
            bundle,
            &instructions,
            tools.descriptors(),
            &history,
            budget.clone(),
        )
        .for_trust(trust);
        cfg.system = ouro_mind::assemble(&prompt_input).system;
        if cfg.system.is_empty() {
            cfg.system
                .push(SystemBlock::cached(ouro_mind::prompt::stable_system_text(
                    bundle,
                    &instructions,
                    trust,
                )));
        }

        let rng = OsRng;
        let cancel = CancelToken::new();
        let model = SessionMediaExecutor::new(
            model.as_ref(),
            bundle.root(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        );
        // A habit's history is read at the trust it runs with now.
        let looped = crate::TrimmingExecutor::new(
            &model,
            budget,
            &session,
            self.sink.as_ref(),
            self.clock.as_ref(),
            crate::TurnGuard {
                start: own,
                attempts: Vec::new(),
                evidence_first: true,
            },
            (
                trust,
                None,
                crate::outbound_record::TakenSends::of(&history),
            ),
        );
        looped.state().notice = unseen;
        let to_save = |history: &[Message]| {
            let mut saved = looped.saved(history).into_owned();
            let opening = saved.get_mut(own - looped.dropped());
            looped.keep_untold(history, opening);
            saved
        };
        let deps = TurnDeps {
            model: &looped,
            tools: tools.as_ref(),
            hooks: &hooks,
            policy: &self.policy,
            approvals: self.store.as_ref(),
            telemetry: self.sink.as_ref(),
            redactor: self.redactor.as_ref(),
            clock: self.clock.as_ref(),
            rng: &rng,
            cancel: &cancel,
        };
        let injected = ouro_core::turn::session_start(&deps, &cfg);
        if !injected.is_empty() {
            append_volatile_block(&mut cfg.system, &injected.join("\n"));
        }
        // Saved after every finished step under expected-generation CAS, so a run that fails
        // keeps what it did while a stale writer never overwrites newer history.
        let mut checkpoint = |history: &[Message]| match persist_session_history_cas(
            &self.store,
            bundle.root(),
            &hist_path,
            &to_save(history),
            &session,
            history_gen.get(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        ) {
            Ok(new_gen) => {
                history_gen.set(new_gen);
                view.saved(self.clock.now_ms());
            }
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "scheduler",
                        "history_checkpoint_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("session_id", session.as_str())
                    .attr("error", error.to_string()),
                );
            }
        };
        let handed_off = InTurn::begin(&self.store, &self.redactor, &session, &cancel, trust);
        let own_jobs = OwnJobs::of_turn(&self.store, &self.redactor, &session, self.clock.now_ms());
        let mut news = |history: &[Message]| {
            let news = view.news(self.clock.now_ms());
            let mut news = Vec::from_iter(news.map(|text| self.redactor.redact(&text)));
            news.extend(own_jobs.news(history));
            news.extend(handed_off.news(history));
            Ok(news)
        };
        let observer = TurnObserver {
            on_delta: None,
            on_step_complete: Some(&mut checkpoint),
            news: Some(&mut news),
            turn_id: None,
        };
        let outcome = run_turn_observed(
            &deps,
            &cfg,
            &mut history,
            ouro_mind::prompt::attach_turn_context(&Message::user_text(prompt), &evidence),
            observer,
        );
        own_jobs.end(
            &history,
            outcome.as_ref().is_ok_and(crate::answered_or_waits),
        );
        handed_off.end(
            &history,
            outcome.as_ref().is_ok_and(crate::answered_or_waits),
        );
        let outcome = outcome.map_err(|e| e.to_string())?;
        let new_gen = persist_session_history_cas(
            &self.store,
            bundle.root(),
            &hist_path,
            &to_save(&history),
            &session,
            history_gen.get(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        )
        .map_err(|error| {
            let error = error.to_string();
            let kept = crate::outbound_record::keep_unsaved(
                bundle.root(),
                &self.store,
                &session,
                trust,
                history.get(own..).unwrap_or_default(),
                self.clock.now_ms(),
            );
            match kept {
                Ok(()) => error,
                Err(e) => format!("{error}; the next run can't be told what it did: {e}"),
            }
        })?;
        history_gen.set(new_gen);

        let (status, raw_text, steps, paid_turn) = match outcome {
            TurnOutcome::Completed { text, steps, .. } => {
                ("completed".to_string(), text, steps, true)
            }
            TurnOutcome::AwaitingApproval(c) => (
                "awaiting_approval".into(),
                format!("awaiting approval for `{}`", c.tool_call.name),
                0,
                true,
            ),
            TurnOutcome::LoopBroken { reason, .. } => {
                ("loop_broken".into(), reason.to_string(), 0, true)
            }
            TurnOutcome::Cancelled => ("cancelled".into(), String::new(), 0, false),
            TurnOutcome::BudgetExceeded { .. } => {
                ("budget_exceeded".into(), String::new(), 0, true)
            }
            TurnOutcome::TimedOut { .. } => ("timed_out".into(), String::new(), 0, true),
        };
        let finished_ms = self.clock.now_ms();
        let summary = truncate_summary(&self.redactor.redact(&raw_text));
        let receipt = HabitReceipt::new(
            format!("rcpt-{habit_id}-{finished_ms}-{}", random_hex(&OsRng, 4)),
            habit_id,
            "habit",
            finished_ms,
            status.clone(),
            steps,
            summary.clone(),
            paid_turn,
        );
        self.store
            .record_habit_receipt(&receipt)
            .map_err(|e| e.to_string())?;
        if let Some(exp) = self.exporter.upgrade() {
            exp.mark_dirty();
        }
        Ok(HabitRunOutcome {
            habit_id: habit_id.to_string(),
            status,
            steps,
            summary,
            receipt,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_arc::{ScheduledTask, TurnStatus};
    use ouro_core::{ManualClock, ModelError, ModelEvent, ModelRequest, ModelStream, Usage};
    use std::cell::RefCell;
    use std::fs;

    struct CountingModel(AtomicUsize);

    impl ModelExecutor for CountingModel {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            SyntheticModel.complete(request, cancel)
        }
    }

    struct RestModel;

    impl ModelExecutor for RestModel {
        fn complete(
            &self,
            _request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            Ok(Box::new(
                [
                    ModelEvent::Block(ouro_core::ContentBlock::ToolUse {
                        id: "call-rest".into(),
                        name: "rest".into(),
                        input: serde_json::json!({"reason": "already known"}),
                    }),
                    ModelEvent::Usage(Usage::default()),
                    ModelEvent::Stop(ouro_core::StopReason::ToolUse),
                ]
                .into_iter()
                .map(Ok),
            ))
        }
    }

    fn bundle(root: &std::path::Path, with_pulse: bool) {
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::create_dir_all(root.join("habits")).unwrap();
        fs::write(root.join(".gitignore"), "state/\n").unwrap();
        fs::write(
            root.join("agent.json"),
            r#"{"name":"busy-recovery","outward":{"provider":"synthetic","model":"synthetic-outward"},"inner":{"provider":"synthetic","model":"synthetic-inner"},"senses":{"cli":{"enabled":true}}}"#,
        )
        .unwrap();
        fs::write(root.join("psyche/SOUL.md"), "Helpful and truthful.\n").unwrap();
        fs::write(
            root.join("habits/heartbeat.md"),
            "---\ncadence: 30m\nstatus: paused\n---\nBeat.\n",
        )
        .unwrap();
        if with_pulse {
            fs::write(
                root.join("habits/pulse.md"),
                "---\ntitle: Pulse\ncadence: 30m\nstatus: active\n---\nCheck pulse.\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn a_scheduled_task_retries_after_a_busy_history_read_without_a_failed_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-task.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        store
            .create_scheduled_task(&ScheduledTask {
                id: "busy-task".into(),
                title: "Busy task".into(),
                prompt: "Do the task.".into(),
                schedule: "once".into(),
                next_run_ms: Some(clock.now_ms()),
                last_run_ms: None,
                enabled: true,
                one_shot: true,
                target_sense: None,
                target_conversation_id: None,
                created_by_session: None,
                status: "active".into(),
                claim_token: None,
                claimed_at_ms: None,
                created_at_ms: Some(clock.now_ms()),
                trust: Some("own".into()),
                machine_id: None,
                peer_warnings: None,
            })
            .unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );

        crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));
        let first = scheduler.tick();

        assert!(first.tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
        assert!(store.latest_habit_receipt("busy-task").unwrap().is_none());
        let task = store.get_scheduled_task("busy-task").unwrap().unwrap().body;
        assert_eq!(task.status, "active");
        assert_eq!(task.next_run_ms, Some(clock.now_ms()));

        let second = scheduler.tick();
        assert_eq!(second.tasks_ran, ["busy-task"]);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            store
                .latest_habit_receipt("busy-task")
                .unwrap()
                .unwrap()
                .outcome,
            "completed"
        );
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_saved_scheduled_answer_waits_for_its_busy_history_and_then_completes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-saved-answer.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        store
            .create_scheduled_task(&ScheduledTask {
                id: "saved-answer".into(),
                title: "Saved answer".into(),
                prompt: "Answer once.".into(),
                schedule: "once".into(),
                next_run_ms: Some(clock.now_ms()),
                last_run_ms: None,
                enabled: true,
                one_shot: true,
                target_sense: None,
                target_conversation_id: None,
                created_by_session: None,
                status: "active".into(),
                claim_token: None,
                claimed_at_ms: None,
                created_at_ms: Some(clock.now_ms()),
                trust: Some("own".into()),
                machine_id: None,
                peer_warnings: None,
            })
            .unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let run_key = format!("scheduled:saved-answer:{}", clock.now_ms());
        let mut request = TurnRequest::new("scheduled:saved-answer", "Answer once.");
        request.lane = LaneName::Inner;
        request.trust = Trust::Family;
        request.transport = Some("scheduler".into());
        request.inbound_key = Some(run_key);
        let first = daemon
            .try_run_scheduled_turn_arc(&request, model.clone() as Arc<dyn ModelExecutor>)
            .unwrap()
            .unwrap();
        assert_eq!(first.status, "completed");
        assert_eq!(model.0.load(Ordering::SeqCst), 1);

        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));
        daemon.capture_test_telemetry();
        let put_off = scheduler.tick();

        assert!(put_off.tasks_ran.is_empty());
        assert!(
            store
                .list_habit_receipts(Some("saved-answer"))
                .unwrap()
                .is_empty(),
            "what it delivered isn't known until its history can be read"
        );
        let events = daemon.telemetry();
        assert!(
            events
                .iter()
                .any(|e| e.component == "scheduler" && e.name == "run_put_off"),
            "{events:?}"
        );

        let settled = scheduler.tick();
        assert_eq!(settled.tasks_ran, ["saved-answer"]);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let receipts = store.list_habit_receipts(Some("saved-answer")).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, "completed");
        let task = store
            .get_scheduled_task("saved-answer")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(task.status, "completed");
        assert_eq!(task.next_run_ms, None);
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_interval_habit_reuses_its_pending_occurrence_after_a_busy_history_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-habit.ouro");
        bundle(&root, true);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let first_key = format!("habit:pulse:{}", clock.now_ms());

        crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));
        let first = scheduler.tick();

        assert!(first.habits_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
        assert!(store.list_habit_receipts(Some("pulse")).unwrap().is_empty());
        assert_eq!(
            store.turn_attempt(&first_key).unwrap().unwrap().status,
            TurnStatus::Pending
        );

        clock.advance(60_000);
        let second = scheduler.tick();
        assert_eq!(second.habits_ran, ["pulse"]);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.turn_attempt(&first_key).unwrap().unwrap().status,
            TurnStatus::Completed
        );
        let receipts = store.list_habit_receipts(Some("pulse")).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, "completed");
    }

    #[test]
    fn a_saved_scheduled_answer_survives_a_busy_turn_completion() {
        use rusqlite::{Connection, TransactionBehavior};
        use std::sync::mpsc;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-completion.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        daemon.capture_test_telemetry();
        let store = daemon.arc_store().unwrap();
        store
            .create_scheduled_task(&ScheduledTask {
                id: "busy-completion".into(),
                title: "Busy completion".into(),
                prompt: "Answer once.".into(),
                schedule: "once".into(),
                next_run_ms: Some(clock.now_ms()),
                last_run_ms: None,
                enabled: true,
                one_shot: true,
                target_sense: None,
                target_conversation_id: None,
                created_by_session: None,
                status: "active".into(),
                claim_token: None,
                claimed_at_ms: None,
                created_at_ms: Some(clock.now_ms()),
                trust: Some("own".into()),
                machine_id: None,
                peer_warnings: None,
            })
            .unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let (at_completion_tx, at_completion_rx) = mpsc::channel();
        let (locked_tx, locked_rx) = mpsc::channel();
        crate::TEST_BEFORE_TURN_COMPLETION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                at_completion_tx.send(()).unwrap();
                locked_rx.recv().unwrap();
            }));
        });

        let db_path = ouro_arc::bundle_db_path(&root);
        let observe_daemon = Arc::clone(&daemon);
        let lock = std::thread::spawn(move || {
            at_completion_rx.recv().unwrap();
            let mut connection = Connection::open(db_path).unwrap();
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            locked_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if observe_daemon
                    .telemetry()
                    .iter()
                    .any(|e| e.component == "daemon" && e.name == "turn_completion_busy")
                {
                    break;
                }
                std::thread::yield_now();
            }
            transaction.commit().unwrap();
        });

        let tick = scheduler.tick();
        lock.join().unwrap();

        assert!(
            tick.errors.is_empty(),
            "a saved answer must not become a failed scheduled turn: {:?}",
            tick.errors
        );
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let receipt = store
            .latest_habit_receipt("busy-completion")
            .unwrap()
            .unwrap();
        assert_eq!(receipt.outcome, "completed");
        assert!(
            daemon
                .telemetry()
                .iter()
                .any(|e| e.component == "daemon" && e.name == "turn_completion_busy")
        );
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_busy_history_save_is_not_reported_as_unreadable() {
        use rusqlite::{Connection, TransactionBehavior};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-history-save.ouro");
        bundle(&root, false);
        let daemon = Daemon::open(&root).unwrap();
        let _ = daemon.arc_store().unwrap();
        let mut connection = Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();

        let error = daemon.save_history_cas("busy-save", &[], 0).unwrap_err();
        transaction.commit().unwrap();

        assert_eq!(error.code(), "history_save_busy");
        assert!(
            error.to_string().contains("saving session history")
                && error.to_string().contains("found the store busy"),
            "{error}"
        );
    }

    #[test]
    fn a_busy_history_read_fails_a_non_scheduler_turn_instead_of_deferring_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-chat-history.ouro");
        bundle(&root, false);
        let daemon = Daemon::open(&root).unwrap();
        let shared = Arc::clone(daemon.ensure_state().unwrap());
        let store = Arc::clone(&shared.arc);
        let model = CountingModel(AtomicUsize::new(0));
        let mut request = TurnRequest::new("chat", "Answer once.");
        request.inbound_key = Some("cli:busy-chat".into());
        crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));

        let error = daemon
            .run_journaled(
                &request,
                "synthetic",
                &shared,
                &model,
                None,
                None,
                "cli",
                None,
                crate::startup::Preparation::new(&daemon),
            )
            .unwrap_err();

        assert!(matches!(error, DaemonError::HistoryBusy { .. }));
        let turn = store.turn_attempt("cli:busy-chat").unwrap().unwrap();
        assert!(turn.last_error.is_some());
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_rest_whose_final_save_loses_to_a_new_generation_is_kept_for_the_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("rest-stale-final-save.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        daemon.capture_test_telemetry();
        let store = daemon.arc_store().unwrap();
        store
            .create_scheduled_task(&ScheduledTask {
                id: "rest-stale".into(),
                title: "Rest stale".into(),
                prompt: "Decide whether to send.".into(),
                schedule: "once".into(),
                next_run_ms: Some(clock.now_ms()),
                last_run_ms: None,
                enabled: true,
                one_shot: true,
                target_sense: None,
                target_conversation_id: None,
                created_by_session: None,
                status: "active".into(),
                claim_token: None,
                claimed_at_ms: Some(clock.now_ms()),
                created_at_ms: Some(clock.now_ms()),
                trust: Some("own".into()),
                machine_id: None,
                peer_warnings: None,
            })
            .unwrap();
        let store_for_hook = store.clone();
        crate::TEST_AFTER_HISTORY_CHECKPOINT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |session| {
                let history = store_for_hook
                    .session_history_blob_with_generation(session)
                    .unwrap()
                    .unwrap();
                let messages = vec![ouro_core::Message::user_text(
                    "another writer replaced history",
                )];
                let body = serde_json::to_string(&messages).unwrap();
                store_for_hook
                    .put_session_history_blob_cas(session, &body, history.generation)
                    .unwrap()
                    .expect("the competing generation must win");
            }));
        });
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(RestModel) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );

        let report = scheduler.tick();

        assert_eq!(report.tasks_ran, ["rest-stale"]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            daemon.telemetry().iter().any(|event| {
                event.component == "daemon" && event.name == "history_final_save_failed"
            }),
            "{:?}",
            daemon.telemetry()
        );
        let saved = store
            .session_history_blob_with_generation("scheduled:rest-stale")
            .unwrap()
            .unwrap();
        assert!(
            saved
                .body
                .contains(crate::hands::outbound_record::UNSAVED_PREFIX),
            "the next turn must be told what the unsaved rest did: {}",
            saved.body
        );
    }

    struct Counted<M>(AtomicUsize, M);

    impl<M: ModelExecutor> ModelExecutor for Counted<M> {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.complete(request, cancel)
        }
    }

    /// Another connection takes the store's write lock just before the next run saves its
    /// finished history, and keeps it until that run has given up on closing its turn.
    fn hold_the_store_from_the_final_save(
        root: &std::path::Path,
        daemon: &Arc<Daemon>,
    ) -> JoinHandle<()> {
        let (lock, released) = hold_the_store_until(root, daemon, "turn_completion_busy");
        crate::TEST_BEFORE_FINAL_HISTORY_SAVE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| lock()));
        });
        released
    }

    /// The first half takes the store's write lock when called; the second lets go of it once the
    /// daemon has reported `event`.
    fn hold_the_store_until(
        root: &std::path::Path,
        daemon: &Arc<Daemon>,
        event: &'static str,
    ) -> (Box<dyn FnOnce()>, JoinHandle<()>) {
        let (locked, held) = std::sync::mpsc::channel();
        let path = ouro_arc::bundle_db_path(root);
        let lock: Box<dyn FnOnce()> = Box::new(move || {
            let connection = rusqlite::Connection::open(path).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(connection).unwrap();
        });
        let daemon = Arc::clone(daemon);
        let released = std::thread::spawn(move || {
            let connection = held.recv().expect("the run never saved its history");
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            while count_events(&daemon, event) == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            connection.execute_batch("COMMIT").unwrap();
        });
        (lock, released)
    }

    fn count_events(daemon: &Daemon, name: &str) -> usize {
        let events = daemon.telemetry();
        let named = |e: &&TelemetryEvent| e.component == "daemon" && e.name == name;
        events.iter().filter(named).count()
    }

    /// Runs what is due while the store is locked, checks that it left one receipt with `outcome`
    /// and a closed turn, then starts the daemon again. Returns it and its scheduler.
    fn finish_under_a_lock_and_restart(
        root: &std::path::Path,
        clock: &Arc<ManualClock>,
        model: Arc<dyn ModelExecutor>,
        task: Option<&ScheduledTask>,
        id: &str,
        outcome: &str,
    ) -> (Arc<Daemon>, BackgroundScheduler) {
        let open = || {
            let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
            let scheduler = BackgroundScheduler::new(
                Arc::clone(&daemon),
                Arc::clone(&model),
                SchedulerConfig::default(),
            );
            (daemon, scheduler)
        };
        let (daemon, scheduler) = open();
        daemon.capture_test_telemetry();
        let store = daemon.arc_store().unwrap();
        if let Some(task) = task {
            store.create_scheduled_task(task).unwrap();
        }
        let session = if task.is_some() { "scheduled" } else { "habit" };
        let key = format!("{session}:{id}:{}", clock.now_ms());

        let lock = hold_the_store_from_the_final_save(root, &daemon);
        let ran = scheduler.tick();
        lock.join().unwrap();

        assert!(ran.errors.is_empty(), "{:?}", ran.errors);
        assert_eq!(count_events(&daemon, "history_final_save_failed"), 1);
        assert_eq!(count_events(&daemon, "turn_completion_busy"), 1);
        let receipts = store.list_habit_receipts(Some(id)).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, outcome);
        let turn = store.turn_attempt(&key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed);

        drop((scheduler, store, daemon));
        let (daemon, scheduler) = open();
        let replayed = daemon.recover_turns(|_| true).unwrap();
        assert!(replayed.is_empty(), "{replayed:?}");
        (daemon, scheduler)
    }

    fn task_due(id: &str, now_ms: u64, schedule: &str, target: Option<&str>) -> ScheduledTask {
        ScheduledTask {
            id: id.into(),
            title: "Stretch break".into(),
            prompt: "Decide whether to remind the owner.".into(),
            schedule: schedule.into(),
            next_run_ms: Some(now_ms),
            last_run_ms: None,
            enabled: true,
            one_shot: schedule == "once",
            target_sense: target.map(Into::into),
            target_conversation_id: target.map(|_| "conv-owner".into()),
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(now_ms),
            trust: Some("family".into()),
            machine_id: None,
            peer_warnings: None,
        }
    }

    #[test]
    fn a_one_shot_task_that_rested_under_a_lock_is_not_run_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("rest-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let model = Arc::new(Counted(AtomicUsize::new(0), RestModel));
        let task = task_due("rest-lock", clock.now_ms(), "once", Some("teams"));
        let (daemon, scheduler) = finish_under_a_lock_and_restart(
            &root,
            &clock,
            model.clone(),
            Some(&task),
            "rest-lock",
            "rested",
        );

        clock.advance(24 * 3_600_000);
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let store = daemon.arc_store().unwrap();
        let task = store.get_scheduled_task("rest-lock").unwrap().unwrap().body;
        assert_eq!((task.status.as_str(), task.next_run_ms), ("rested", None));
    }

    #[test]
    fn a_one_shot_task_that_answered_under_a_lock_is_not_run_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("answer-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let model = Arc::new(Counted(AtomicUsize::new(0), SyntheticModel));
        let task = task_due("answer-lock", clock.now_ms(), "once", None);
        let (_daemon, scheduler) = finish_under_a_lock_and_restart(
            &root,
            &clock,
            model.clone(),
            Some(&task),
            "answer-lock",
            "completed",
        );

        clock.advance(24 * 3_600_000);
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_repeating_task_that_answered_under_a_lock_does_its_next_run_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repeat-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let model = Arc::new(Counted(AtomicUsize::new(0), SyntheticModel));
        let task = task_due("repeat-lock", clock.now_ms(), "every 1h", None);
        let (daemon, scheduler) = finish_under_a_lock_and_restart(
            &root,
            &clock,
            model.clone(),
            Some(&task),
            "repeat-lock",
            "completed",
        );

        let store = daemon.arc_store().unwrap();
        let task = store.get_scheduled_task("repeat-lock").unwrap().unwrap();
        let next = task.body.next_run_ms.unwrap();
        clock.advance(next - clock.now_ms());
        assert_eq!(scheduler.tick().tasks_ran, ["repeat-lock"]);
        assert_eq!(model.0.load(Ordering::SeqCst), 2);
        let receipts = store.list_habit_receipts(Some("repeat-lock")).unwrap();
        assert_eq!(receipts.len(), 2);
        let key = format!("scheduled:repeat-lock:{next}");
        assert!(store.turn_attempt(&key).unwrap().is_some());
    }

    #[test]
    fn a_habit_that_answered_under_a_lock_does_its_next_run_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("habit-lock.ouro");
        bundle(&root, true);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let model = Arc::new(Counted(AtomicUsize::new(0), SyntheticModel));
        let (daemon, scheduler) = finish_under_a_lock_and_restart(
            &root,
            &clock,
            model.clone(),
            None,
            "pulse",
            "completed",
        );

        clock.advance(31 * 60_000);
        assert_eq!(scheduler.tick().habits_ran, ["pulse"]);
        assert_eq!(model.0.load(Ordering::SeqCst), 2);
        let store = daemon.arc_store().unwrap();
        assert_eq!(store.list_habit_receipts(Some("pulse")).unwrap().len(), 2);
    }

    #[test]
    fn an_answer_found_after_a_restart_completes_when_the_store_is_busy_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("answer-found.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let open = || {
            let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
            daemon.capture_test_telemetry();
            daemon
        };
        let model = Arc::new(Counted(AtomicUsize::new(0), SyntheticModel));
        let daemon = open();
        let store = daemon.arc_store().unwrap();
        let task = task_due("answer-found", clock.now_ms(), "once", None);
        store.create_scheduled_task(&task).unwrap();
        let key = format!("scheduled:answer-found:{}", clock.now_ms());
        let mut request = TurnRequest::new("scheduled:answer-found", task.prompt.as_str());
        request.lane = LaneName::Inner;
        request.trust = Trust::Family;
        request.transport = Some("scheduler".into());
        request.inbound_key = Some(key.clone());

        // It answers, but the daemon stops before the turn is closed or the task has its receipt.
        let released = hold_the_store_from_the_final_save(&root, &daemon);
        let answered = daemon
            .try_run_scheduled_turn_arc(&request, model.clone())
            .unwrap()
            .unwrap();
        released.join().unwrap();
        assert_eq!(answered.status, "completed");
        let turn = store.turn_attempt(&key).unwrap().unwrap();
        assert_ne!(turn.status, TurnStatus::Completed);
        drop((store, daemon));

        let daemon = open();
        daemon.recover_turns(|_| true).unwrap();
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let (lock, released) = hold_the_store_until(&root, &daemon, "history_final_save_failed");
        let mut lock = Some(lock);
        crate::TEST_BEFORE_ORDINARY_HISTORY_SAVE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_, _| {
                if let Some(lock) = lock.take() {
                    lock();
                }
                false
            }));
        });
        let settled = scheduler.tick();
        released.join().unwrap();

        assert_eq!(count_events(&daemon, "history_final_save_failed"), 1);
        assert_eq!(settled.tasks_ran, ["answer-found"]);
        assert!(settled.errors.is_empty(), "{:?}", settled.errors);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let store = daemon.arc_store().unwrap();
        let receipts = store.list_habit_receipts(Some("answer-found")).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, "completed");
    }

    /// Calls `lock` as the model starts to answer, before anything of the answer is saved.
    struct LocksAsItAnswers(Mutex<Option<Box<dyn FnOnce() + Send>>>, AtomicUsize);

    impl ModelExecutor for LocksAsItAnswers {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            if let Some(lock) = self.0.lock().unwrap().take() {
                lock();
            }
            SyntheticModel.complete(request, cancel)
        }
    }

    /// Runs what is due with the store locked from before the answer is first saved until the pass
    /// is over. Returns the daemon, its scheduler, its model and that pass.
    fn answer_under_a_lock_that_outlasts_the_pass(
        root: &std::path::Path,
        clock: &Arc<ManualClock>,
        task: Option<&ScheduledTask>,
    ) -> (
        Arc<Daemon>,
        BackgroundScheduler,
        Arc<LocksAsItAnswers>,
        TickReport,
    ) {
        let (locked, held) = std::sync::mpsc::channel();
        let path = ouro_arc::bundle_db_path(root);
        let model = Arc::new(LocksAsItAnswers(
            Mutex::new(Some(Box::new(move || {
                let connection = rusqlite::Connection::open(path).unwrap();
                connection.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked.send(connection).unwrap();
            }))),
            AtomicUsize::new(0),
        ));
        let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
        daemon.capture_test_telemetry();
        if let Some(task) = task {
            let store = daemon.arc_store().unwrap();
            store.create_scheduled_task(task).unwrap();
        }
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let ran = scheduler.tick();
        held.recv().unwrap().execute_batch("COMMIT").unwrap();
        (daemon, scheduler, model, ran)
    }

    #[test]
    fn a_task_answered_under_a_lock_that_outlasts_its_pass_is_closed_by_the_next_and_not_run_again()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("long-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let task = task_due("long-lock", clock.now_ms(), "once", None);
        let key = format!("scheduled:long-lock:{}", clock.now_ms());
        let (daemon, scheduler, model, ran) =
            answer_under_a_lock_that_outlasts_the_pass(&root, &clock, Some(&task));
        assert_eq!(ran.tasks_ran, ["long-lock"]);
        let store = daemon.arc_store().unwrap();
        assert!(
            store
                .list_habit_receipts(Some("long-lock"))
                .unwrap()
                .is_empty(),
            "the lock did not outlast the pass"
        );

        assert!(scheduler.tick().tasks_ran.is_empty());
        let receipts = store.list_habit_receipts(Some("long-lock")).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, "completed");
        let turn = store.turn_attempt(&key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed);
        let settled = store.get_scheduled_task("long-lock").unwrap().unwrap().body;
        assert_eq!(settled.status, "completed");

        clock.advance(24 * 3_600_000);
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.1.load(Ordering::SeqCst), 1);

        // Its answer never reached the history, so the session is told of it.
        daemon.drain_outbound_records("scheduled:long-lock");
        let kept = load_session_history_authoritative(&store, "scheduled:long-lock", &root)
            .unwrap()
            .messages;
        let kept = serde_json::to_string(&kept).unwrap();
        assert!(kept.contains("- you wrote: synthetic"), "{kept}");
    }

    #[test]
    fn a_repeating_task_goes_on_after_a_lock_that_outlasts_its_pass() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("long-repeat.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let task = task_due("long-repeat", clock.now_ms(), "every 30m", None);
        let (daemon, scheduler, model, _) =
            answer_under_a_lock_that_outlasts_the_pass(&root, &clock, Some(&task));

        assert!(scheduler.tick().tasks_ran.is_empty());
        clock.advance(31 * 60_000);
        assert_eq!(scheduler.tick().tasks_ran, ["long-repeat"]);
        assert_eq!(model.1.load(Ordering::SeqCst), 2);
        let store = daemon.arc_store().unwrap();
        let receipts = store.list_habit_receipts(Some("long-repeat")).unwrap();
        assert_eq!(receipts.len(), 2);
    }

    #[test]
    fn a_habit_goes_on_after_a_lock_that_outlasts_its_pass() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("long-habit.ouro");
        bundle(&root, true);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let (daemon, scheduler, model, ran) =
            answer_under_a_lock_that_outlasts_the_pass(&root, &clock, None);
        assert_eq!(ran.habits_ran, ["pulse"]);

        assert!(scheduler.tick().habits_ran.is_empty());
        clock.advance(31 * 60_000);
        assert_eq!(scheduler.tick().habits_ran, ["pulse"]);
        assert_eq!(model.1.load(Ordering::SeqCst), 2);
        let store = daemon.arc_store().unwrap();
        let receipts = store.list_habit_receipts(Some("pulse")).unwrap();
        assert_eq!(receipts.len(), 2);
        assert!(receipts.iter().all(|r| r.outcome == "completed"));
    }

    #[test]
    fn a_run_that_finds_the_store_locked_before_it_starts_is_put_off_and_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-started.ouro");
        bundle(&root, true);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        let model = Arc::new(LocksAsItAnswers(Mutex::new(None), AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );

        let connection = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(scheduler.tick().habits_ran.is_empty());
        connection.execute_batch("COMMIT").unwrap();
        assert_eq!(model.1.load(Ordering::SeqCst), 0);

        assert_eq!(scheduler.tick().habits_ran, ["pulse"]);
        assert_eq!(model.1.load(Ordering::SeqCst), 1);
        assert_eq!(store.list_habit_receipts(Some("pulse")).unwrap().len(), 1);
    }

    #[test]
    fn a_pause_does_not_hold_up_the_writes_that_end_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("paused-close.ouro");
        bundle(&root, true);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let (daemon, scheduler, _, _) =
            answer_under_a_lock_that_outlasts_the_pass(&root, &clock, None);
        let store = daemon.arc_store().unwrap();
        assert!(store.list_habit_receipts(Some("pulse")).unwrap().is_empty());

        daemon.set_paused(true).unwrap();
        assert!(scheduler.tick().skipped_paused);
        assert_eq!(store.list_habit_receipts(Some("pulse")).unwrap().len(), 1);
    }

    /// Locks the store as it is asked, and then fails.
    struct LocksAndFails(LocksAsItAnswers);

    impl ModelExecutor for LocksAndFails {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            drop(self.0.complete(request, cancel)?);
            Err(ModelError::InvalidRequest("made up".into()))
        }
    }

    #[test]
    fn a_turn_that_failed_under_a_lock_is_closed_with_its_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("failed-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let (locked, held) = std::sync::mpsc::channel();
        let path = ouro_arc::bundle_db_path(&root);
        let model = LocksAndFails(LocksAsItAnswers(
            Mutex::new(Some(Box::new(move || {
                let connection = rusqlite::Connection::open(path).unwrap();
                connection.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked.send(connection).unwrap();
            }))),
            AtomicUsize::new(0),
        ));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        let now = clock.now_ms();
        store
            .create_scheduled_task(&task_due("failed-lock", now, "every 30m", None))
            .unwrap();
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(model) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        scheduler.tick();
        held.recv().unwrap().execute_batch("COMMIT").unwrap();
        let key = format!("scheduled:failed-lock:{now}");
        let turn = || store.turn_attempt(&key).unwrap().unwrap();
        assert_eq!(
            turn().status,
            TurnStatus::Running,
            "the lock did not outlast the pass"
        );

        scheduler.tick();
        assert_eq!(turn().status, TurnStatus::Abandoned);
        assert!(turn().last_error.unwrap().contains("made up"));
        let receipts = store.list_habit_receipts(Some("failed-lock")).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].outcome, "failed");
    }

    #[test]
    fn a_task_left_running_is_put_back_once_a_store_locked_at_the_start_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("start-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        let now = clock.now_ms();
        store
            .create_scheduled_task(&task_due("start-lock", now, "once", None))
            .unwrap();
        store
            .claim_due_scheduled_task(now, "an earlier process", false, &[])
            .unwrap()
            .unwrap();
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );

        let connection = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(scheduler.tick().tasks_ran.is_empty());
        connection.execute_batch("COMMIT").unwrap();

        assert_eq!(scheduler.tick().tasks_ran, ["start-lock"]);
    }

    /// Records a message from `session` and starts its turn, which fails if it `fails`.
    fn message(store: &ArcStore, session: &str, key: &str, fails: bool) {
        let mut payload = serde_json::to_value(TurnRequest::new(session, "Hello?")).unwrap();
        payload["owner"] = crate::hands::tools::child_registry::owner();
        let event = ouro_arc::InboundEvent {
            transport: "cli",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn(key, 3, 1).unwrap();
        if fails {
            store.fail_turn(key, "no route", 3).unwrap();
        }
    }

    fn wake_for_failed(store: &ArcStore, now_ms: u64) -> ScheduledTask {
        store.wake_task(
            format!("{}1", ouro_arc::UNANSWERED_WAKE),
            "Messages that failed".into(),
            "List them.".into(),
            Trust::Family.as_str(),
            now_ms,
        )
    }

    #[test]
    fn a_wake_that_was_put_off_settles_the_failed_messages_it_showed_in_the_end() {
        for grows in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("changed-list.ouro");
            bundle(&root, false);
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
            let store = daemon.arc_store().unwrap();
            message(&store, "ann", "ann-1", true);
            if !grows {
                message(&store, "bob", "bob-1", true);
            }
            let wake = wake_for_failed(&store, clock.now_ms());
            store.create_local_task(&wake, None).unwrap();
            let model = Arc::new(CountingModel(AtomicUsize::new(0)));
            let scheduler = BackgroundScheduler::new(
                Arc::clone(&daemon),
                model.clone() as Arc<dyn ModelExecutor>,
                SchedulerConfig::default(),
            );
            crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));
            assert!(scheduler.tick().tasks_ran.is_empty());
            assert_eq!(model.0.load(Ordering::SeqCst), 0);

            // Bob's message fails only now, or his next one runs and may show it.
            match grows {
                true => message(&store, "bob", "bob-1", true),
                false => message(&store, "bob", "bob-2", false),
            }
            assert_eq!(scheduler.tick().tasks_ran, [wake.id.as_str()]);
            assert_eq!(model.0.load(Ordering::SeqCst), 1);
            let status = |key: &str| store.turn_attempt(key).unwrap().unwrap().status;
            assert_eq!(status("ann-1"), TurnStatus::Abandoned);
            let bob = match grows {
                true => TurnStatus::Abandoned,
                false => TurnStatus::Pending,
            };
            assert_eq!(status("bob-1"), bob, "grows: {grows}");
            let left = store.get_scheduled_task(&wake.id).unwrap().unwrap().body;
            assert_eq!(left.next_run_ms.is_some(), !grows, "{left:?}");
        }
    }

    #[test]
    fn a_wake_that_a_hook_blocked_told_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blocked-wake.ouro");
        bundle(&root, false);
        let hooks = root.join("hooks.json");
        std::fs::write(
            &hooks,
            r#"{"hooks":[{"event":"turnStart","action":{"decision":"block","reason":"paused"}}]}"#,
        )
        .unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        message(&store, "ann", "ann-1", true);
        let wake = wake_for_failed(&store, clock.now_ms());
        store.create_local_task(&wake, None).unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let status = || store.turn_attempt("ann-1").unwrap().unwrap().status;
        assert_eq!(scheduler.tick().tasks_ran, [wake.id.as_str()]);
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
        assert_eq!(status(), TurnStatus::Pending, "nobody was told of it");

        std::fs::remove_file(&hooks).unwrap();
        clock.advance(600_000);
        assert_eq!(scheduler.tick().tasks_ran, [wake.id.as_str()]);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        assert_eq!(status(), TurnStatus::Abandoned);
    }

    #[test]
    fn a_wake_answered_under_a_lock_settles_what_it_told_on_the_next_pass_and_tells_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("told-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let store = Daemon::open(&root).unwrap().arc_store().unwrap();
        message(&store, "ann", "ann-1", true);
        let wake = wake_for_failed(&store, clock.now_ms());
        let (_daemon, scheduler, model, _) =
            answer_under_a_lock_that_outlasts_the_pass(&root, &clock, Some(&wake));
        let status = || store.turn_attempt("ann-1").unwrap().unwrap().status;
        assert_eq!(
            status(),
            TurnStatus::Pending,
            "the lock did not outlast the pass"
        );

        scheduler.tick();
        assert_eq!(status(), TurnStatus::Abandoned);
        let task = store.get_scheduled_task(&wake.id).unwrap().unwrap().body;
        assert_eq!(task.status, "completed");
        clock.advance(600_000);
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(model.1.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_scheduled_run_does_not_need_to_note_failed_messages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("no-note.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        store
            .create_scheduled_task(&task_due("no-note", clock.now_ms(), "every 30m", None))
            .unwrap();
        rusqlite::Connection::open(ouro_arc::bundle_db_path(&root))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_note BEFORE UPDATE ON inbound_journal \
                 WHEN json_extract(NEW.payload, '$.read_failed') IS NOT NULL \
                 BEGIN SELECT RAISE(ABORT, 'it can not be noted'); END",
            )
            .unwrap();
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        let ran = scheduler.tick();
        assert!(ran.errors.is_empty(), "{:?}", ran.errors);
        let receipts = store.list_habit_receipts(Some("no-note")).unwrap();
        assert_eq!(receipts[0].outcome, "completed");
    }

    #[test]
    fn a_task_that_could_not_be_put_back_runs_on_the_next_pass() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("release-lock.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        // The first pass puts back whatever an earlier daemon left claimed.
        scheduler.tick();
        let store = daemon.arc_store().unwrap();
        let now = clock.now_ms();
        store
            .create_scheduled_task(&task_due("release-lock", now, "once", None))
            .unwrap();
        let claimed = store
            .claim_due_scheduled_task(now, "claim", false, &[])
            .unwrap()
            .unwrap();

        let connection = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut report = TickReport::default();
        scheduler.release(&store, &claimed, &mut report);
        connection.execute_batch("COMMIT").unwrap();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        let task = store.get_scheduled_task("release-lock").unwrap().unwrap();
        assert_eq!(task.body.status, "running");

        assert_eq!(scheduler.tick().tasks_ran, ["release-lock"]);
    }

    #[test]
    fn a_habit_held_by_its_previous_process_leaves_the_pass_slot_for_other_due_work() {
        for held_id in ["alpha", "heartbeat"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join("habits")).unwrap();
            std::fs::write(
            root.join("agent.json"),
            r#"{"name":"synthetic","outward":{"provider":"synthetic","model":"synthetic-1"},"inner":{"provider":"synthetic","model":"synthetic-1"}}"#,
        ).unwrap();
            for id in [held_id, "beta"] {
                std::fs::write(
                    root.join(format!("habits/{id}.md")),
                    format!("---\ncadence: 1h\n---\nRun {id}.\n"),
                )
                .unwrap();
            }
            let now = 1_800_000;
            let clock = Arc::new(ouro_core::ManualClock::new(now));
            let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
            let arc = daemon.arc_store().unwrap();
            let session = format!("habit:{held_id}");
            let key = format!("{session}:{now}");
            let mut req = TurnRequest::new(&session, &format!("Run {held_id}."));
            req.lane = LaneName::Inner;
            req.trust = Trust::Family;
            req.inbound_key = Some(key.clone());
            let mut payload = serde_json::to_value(req).unwrap();
            payload["owner"] = json!({"boot":"synthetic", "owner_pid":0, "owner_start":0});
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "scheduler",
                    idempotency_key: &key,
                    payload: &payload,
                },
                now,
            )
            .unwrap();
            arc.begin_turn(&key, 9, now).unwrap();
            assert!(daemon.recover_turns(|_| false).unwrap().is_empty());
            assert!(daemon.is_session_taken(&session));
            let scheduler = BackgroundScheduler::new(
                daemon.clone(),
                Arc::new(SyntheticModel),
                SchedulerConfig {
                    max_runs_per_tick: 1,
                    ..SchedulerConfig::default()
                },
            );
            let queued = RefCell::new(Vec::new());
            let mut report = TickReport::default();
            {
                let start = |arc: &ArcStore,
                             rec: &Record,
                             req: &TurnRequest,
                             run: HabitRun,
                             remaining: Arc<AtomicUsize>| {
                    queued.borrow_mut().push((
                        arc.clone(),
                        rec.clone(),
                        req.clone(),
                        run,
                        remaining,
                    ));
                    Ok(())
                };
                scheduler.run_habits(&arc, now, Some(&start), &mut report);
            }
            // No worker runs until admission has finished, so refunds cannot rescue this pass.
            for (arc, rec, req, run, remaining) in queued.into_inner() {
                let _run = run;
                scheduler.run_habit(&arc, &rec, &req, &remaining, &mut report);
            }
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(report.skipped_session_busy, usize::from(held_id == "alpha"));
            assert_eq!(report.habits_ran, ["beta"]);
            assert!(arc.list_habit_receipts(Some(held_id)).unwrap().is_empty());
            assert_eq!(
                arc.turn_attempt(&key).unwrap().unwrap().status,
                ouro_arc::TurnStatus::Running
            );
            assert!(daemon.is_session_taken(&session));

            clock.advance(120_000);
            let live = daemon.status().unwrap();
            assert_eq!(live["habit_process_waits"], json!([held_id]));
            let observer = Daemon::open(root).unwrap().with_clock(clock.clone());
            for report in [daemon.doctor(), observer.doctor_with_status(Some(&live))] {
                let fault = report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|fault| {
                        fault["code"] == HABIT_LATE
                            && fault["message"]
                                .as_str()
                                .is_some_and(|says| says.contains(&format!("`{held_id}`")))
                    })
                    .unwrap();
                let says = fault["message"].as_str().unwrap();
                assert!(
                    says.contains("2 min late") && says.contains("previous process"),
                    "{report}"
                );
            }

            assert!(daemon.recover_turns(|_| true).unwrap().is_empty());
            assert!(!daemon.is_session_taken(&session));
            assert_eq!(daemon.status().unwrap()["habit_process_waits"], json!([]));
            assert_eq!(
                arc.turn_attempt(&key).unwrap().unwrap().status,
                ouro_arc::TurnStatus::Pending
            );
            let mut after = TickReport::default();
            scheduler.run_habits(&arc, daemon.clock.now_ms(), None, &mut after);
            assert!(after.errors.is_empty(), "{after:?}");
            assert_eq!(after.habits_ran, [held_id]);
            assert_eq!(
                arc.turn_attempt(&key).unwrap().unwrap().status,
                ouro_arc::TurnStatus::Completed
            );
            assert_eq!(arc.turn_attempt(&key).unwrap().unwrap().attempts, 2);
            assert_eq!(arc.list_habit_receipts(Some(held_id)).unwrap().len(), 1);
            assert_eq!(arc.list_habit_receipts(Some("beta")).unwrap().len(), 1);
        }
    }
}
