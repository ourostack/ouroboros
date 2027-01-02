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

use crate::LaneExecutorRegistry;
use crate::control_api::EventBus;
use crate::credentials::CredentialWait;
use crate::hands::held::{self, MOVED_ON};
use crate::heart::copies::turn_of;
use crate::heart::fresh_look;
use crate::heart::hand_off::{self, InTurn, Went};
use crate::heart::monitors::OwnJobs;
use crate::heart::schedule_tools::{HabitRunOutcome, HabitRunner};
use crate::heart::{habit_pause, notes};
use crate::proprioception::applies::{Applies, Audience};
use crate::recent_exchange::recent_exchange_elsewhere;
use crate::{
    Daemon, DaemonError, Delivered, Result, SYNTHETIC_PROVIDER, SessionMediaExecutor,
    SyntheticModel, TurnReport, TurnRequest, append_volatile_block, format_trust,
    format_utc_iso8601, load_session_history_authoritative, persist_session_history_cas, sanitize,
};
use ouro_arc::{
    ArcStore, ClaimedScheduledTask, DebouncedSnapshotExporter, HabitDue, HabitInput, HabitReceipt,
    KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_SCHEDULED_TASKS, Record, ReminderRelay, ScheduleExpr,
    ScheduledTask, bundle_db_path, extract_habit_status, format_iso8601_utc,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::PolicyEngine;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn};
use ouro_core::turn::{
    Remind, TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, run_turn_observed,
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
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(30);
/// How often the scheduler thread reads job monitors between ticks.
const MONITOR_SCAN_INTERVAL: Duration = Duration::from_secs(1);
// 5 minutes: the #4042 agent 2026-12-27, notice a closure within minutes without calling GitHub every tick; a guess.
const PAUSE_GITHUB_INTERVAL_MS: u64 = 5 * 60_000;

const DEFAULT_MAX_RUNS_PER_TICK: usize = 8;
/// How long after the host took up a person's turn new background turns still wait for it to get
/// ready. Turns on one very busy Mac took 38 s at the median and 101 s at most, 30 December 2026.
const PERSON_FIRST_MS: u64 = 2 * 60 * 1000;
/// Once background turns have been held back this long they start all the same, so a day full of
/// chats never stops them. A reminder this late has no time left to keep. The five minutes are from
/// 62624ec21f; ourostack/ouroboros#5891 made them count from the first wait, not from when it was due.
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
        // A paused watch or question waiting for its file still owns the interrupted occurrence.
        return Ok(Some(task.is_some_and(|t| {
            t.body.enabled
                || t.body.status == ouro_arc::TASK_PAUSED
                || habit_pause::awaiting_file(&t.body)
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
        _ if task.id.starts_with(REFUSAL) => Trust::Stranger,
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
    // Since when a habit was held back for a person. A clock set back can leave that in the future.
    let held_since = |id: &str| {
        let since = match live {
            None => (daemon.habits_after_person.lock())
                .unwrap_or_else(PoisonError::into_inner)
                .get(id)
                .copied(),
            // An older daemon says only which it holds back, so they count from when they were due.
            Some(s) if s.get("habits_held_since_ms").is_none() => s["habits_after_person"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|held| held == id))
                .then_some(0),
            Some(s) => s["habits_held_since_ms"][id].as_u64(),
        };
        since.filter(|at| *at <= now_ms)
    };
    // One held back for a person's turn is on time until it would start all the same.
    let among_copies = live
        .and_then(|s| s["habit_copies_take_ms"].as_u64())
        .unwrap_or_else(|| daemon.copies().map_or(0, |c| c.habits_take_ms()));
    let allowed_ms = |id: &str| {
        let held = held_since(id).is_some();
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
            && let Some(at) = due.next_ms.filter(|at| {
                let from = held_since(&rec.id).map_or(*at, |since| since.max(*at));
                now_ms.saturating_sub(from) > allowed_ms(&rec.id)
            })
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
    /// identity and address, never the approver's or the text of the conversation. Beside it is
    /// the friend who asked, by id.
    pub(crate) fn resumed_habit_origin(
        &self,
        store: &ArcStore,
        session: &str,
        key: Option<&str>,
    ) -> ouro_arc::Result<(Option<ouro_arc::HabitOrigin>, Option<String>)> {
        // `run_habit_now` runs a habit without a key or a journal row.
        let unasked = session
            .starts_with("habit:")
            .then_some(ouro_arc::HabitOrigin::SelfMade);
        let Some(key) = key else {
            return Ok((unasked, None));
        };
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
            return Ok((unasked, None));
        };
        let Some(sense) = row["sense"].as_str() else {
            return Ok((None, None));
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
        Ok((self.new_habit_origin(&req, None), req.friend_id))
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

/// What a run is told when the runs before it were too long for `rhythm`.
fn slower_than_set(arc: &ArcStore, session: &str, rhythm: &str, now_ms: u64) -> String {
    match arc.held_up_by_its_runs(session, rhythm, now_ms) {
        Ok(Some(why)) => format!(
            "Slower than set: it's set to {rhythm}, but {why}. One runs at a time. If somebody \
             asked for this rhythm and doesn't know, tell them. Long work passed to a job of its \
             own would keep it on time.\n"
        ),
        _ => String::new(),
    }
}

/// What a run of `id` is told when a model refused one since the last that ended normally. Such a
/// run may have left nothing in its session to read.
fn blocked_before(arc: &ArcStore, id: &str) -> String {
    let Ok(Some((runs, first_ms))) = arc.refused_in_a_row(id) else {
        return String::new();
    };
    let since = format_iso8601_utc(first_ms);
    let which = match runs {
        1 => format!("a run of this at {since}"),
        n => format!("{n} runs of this since {since}"),
    };
    format!(
        "A model refused {which}, and none has ended normally since. Such a refusal can be a \
         mistake. If somebody would miss what it was for and doesn't know, tell them.\n"
    )
}

const TOOL_GAP_BRIEF: &str = "If one of your own tools failed, or left out something this needed, \
    report it with report_friction even if you found a way round, and mention the report in your \
    result. An ordinary empty answer, a wrong request, or a refusal because of who is asking \
    isn't a broken tool.";

fn build_habit_prompt(
    arc: &ArcStore,
    rec: &Record,
    due: &HabitDue,
    now_ms: u64,
    trust: Trust,
) -> TurnRequest {
    let habit_id = &rec.id;
    let title = rec.body["title"].as_str().unwrap_or(habit_id);
    let body = rec.body["body"].as_str().unwrap_or("");
    let mut cadence_line = due
        .rhythm()
        .map(|c| format!("Rhythm: {c} (yours to change with tune_habit)\n"))
        .unwrap_or_default();
    if let (Some(cadence), None) = (&due.cadence, due.after_activity_ms) {
        cadence_line.push_str(&slower_than_set(
            arc,
            &format!("habit:{habit_id}"),
            cadence,
            now_ms,
        ));
    }
    cadence_line.push_str(&blocked_before(arc, habit_id));
    let look_first = match trust {
        Trust::Stranger => String::new(),
        _ => format!("{}\n\n", fresh_look::LOOK_FIRST),
    };
    let prompt = format!(
        "[Habit: {title} (id: {habit_id})]\n\
         {cadence_line}\
         Triggered at (UTC): {}\n\n\
         {}\n\n{look_first}{TOOL_GAP_BRIEF}",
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

/// The background turns held back for people, look after look, until one finds nobody waiting. It
/// counts from the first of those looks, not from when a run was due: after an outage everything
/// is late, and a person who writes then must still come first.
#[derive(Clone, Copy)]
struct Hold {
    since_ms: u64,
    looked_ms: u64,
}

impl Hold {
    /// The hold as of a look at `now_ms`. After a sleep, a pause or a clock set back it starts anew.
    fn look(before: Option<Self>, now_ms: u64) -> Self {
        let goes_on = before.filter(|h| {
            h.since_ms <= now_ms && now_ms.saturating_sub(h.looked_ms) < PERSON_FIRST_MS
        });
        Self {
            since_ms: goes_on.map_or(now_ms, |h| h.since_ms),
            looked_ms: now_ms,
        }
    }
}

/// The conversation a one-shot reminder must reach (`target_sense` and
/// `target_conversation_id` both set). A hand-off waits for its own delivery.
pub(crate) fn reminder_target(task: &ScheduledTask) -> Option<(&str, &str)> {
    chat_target(task).filter(|_| task.one_shot)
}

/// The conversation `task` is to write in, whether or not it repeats.
pub(super) fn chat_target(task: &ScheduledTask) -> Option<(&str, &str)> {
    let sense = task.target_sense.as_deref().map(str::trim)?;
    let conversation = task.target_conversation_id.as_deref().map(str::trim)?;
    (!sense.is_empty() && !conversation.is_empty()).then_some((sense, conversation))
}

/// When a repeating `task` runs again once its current run is settled. `None` for one that doesn't.
pub(super) fn next_run(task: &ScheduledTask) -> Option<u64> {
    let schedule = (!task.one_shot).then(|| ScheduleExpr::parse(&task.schedule).ok())??;
    schedule.next_run_after(task.last_run_ms.unwrap_or(0))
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
/// can't be read counts as the last attempt, so retries stay bounded. The cut-off runs of one that
/// [`tells_of_lost`] don't count.
fn reminder_attempt(
    arc: &ArcStore,
    task_id: &str,
    since_ms: u64,
) -> std::result::Result<u32, String> {
    let until_heard = tells_of_lost(task_id);
    let earlier = arc
        .list_habit_receipts(Some(task_id))
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|r| r.kind == "scheduled_task" && r.ran_at_ms >= since_ms)
        .filter(|r| r.outcome != NO_MODEL && !(until_heard && r.outcome == GIVEN_UP))
        .count();
    Ok(u32::try_from(earlier).unwrap_or(u32::MAX).saturating_add(1))
}

/// How a run ended that restarts kept cutting off, or whose daemon stopped before it settled a
/// failure.
const GIVEN_UP: &str = "abandoned";

/// How the id of a task that tells of one that was lost begins ([`tell_lost`]), however it was lost.
pub(super) const LOST: &str = "cut-off-";

/// What follows that when a model refused the lost one. It holds none of its words, so when it is
/// refused too there is nothing left to try.
pub(super) const REFUSED: &str = "refused-";

/// How the id of a task that says a message was refused begins. It may do nothing else, so no
/// other task tells of it.
pub(super) const REFUSAL: &str = "refusal-";

/// The longest a task that tells of a lost one waits between tries that nobody heard.
// 1 h: agent mini 2027-01-01, ouroboros#5963, soon enough after a night's outage, and few tries
// while what broke it stays broken; guess, not measured
const UNHEARD_RETRY_MS: u64 = 60 * 60 * 1000;

/// How long what tells of a lost task waits once its usual tries failed, or `None` when it is over.
/// What broke the lost one may still break this one, so it is tried until a turn of it finishes a
/// step: the agent has read it by then. What [goes on the board](hand_off::goes_on_board) ends.
fn until_heard(arc: &ArcStore, id: &str, key: &str, attempt: u32) -> Option<u64> {
    let heard = || (arc.turn_attempt(key).ok().flatten()).is_some_and(|t| t.has_stepped);
    if !tells_of_lost(id) || hand_off::goes_on_board(arc, id) || heard() {
        return None;
    }
    let doubled = attempt.saturating_sub(MAX_REMINDER_ATTEMPTS - 1).min(10);
    Some((REMINDER_RETRY_BACKOFF_MS[1] << doubled).min(UNHEARD_RETRY_MS))
}

const MAY_HAVE_ACTED: &str = "An earlier run of this was cut off before it was done. It may \
     already have sent or changed something, so check what it did before you do it again.\n";

/// Whether this task is there to tell of what was lost. Restarts that cut it off use up none of its
/// tries, and [`until_heard`] says how long one that fails goes on.
pub(super) fn tells_of_lost(task_id: &str) -> bool {
    task_id.starts_with(LOST) || task_id.starts_with(REFUSAL)
}

/// Whether an earlier run of `task` since `since_ms` was given up. For a task that repeats, only
/// its last run counts.
fn was_cut_off(arc: &ArcStore, task: &ScheduledTask, since_ms: u64) -> bool {
    let runs = arc.list_habit_receipts(Some(&task.id)).unwrap_or_default();
    let counted = if task.one_shot { runs.len() } else { 1 };
    runs.iter()
        .filter(|r| r.kind == "scheduled_task" && r.ran_at_ms >= since_ms)
        .take(counted)
        .any(|r| r.outcome == GIVEN_UP)
}

/// Why a one-time task or a watch's wake won't be tried again though it isn't done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lost {
    /// A run of it was cut off, and may have done part of it.
    CutOff,
    /// Its last try failed, ended early or didn't send it.
    Failed,
    /// The chat was given it to say, and nothing shows that it did.
    Handed,
    /// A model refused it. What it was for isn't put to one again.
    Refused,
}

/// How the wake `task` ran for since `since_ms` was lost, once it won't run again. `None` when its
/// last run waits for a yes, which may still see it through, or was stopped by somebody.
pub(super) fn how_lost(arc: &ArcStore, task: &ScheduledTask, since_ms: u64) -> Option<Lost> {
    let runs = arc.list_habit_receipts(Some(&task.id)).unwrap_or_default();
    let mut runs = runs
        .iter()
        .filter(|r| r.kind == "scheduled_task" && r.ran_at_ms >= since_ms)
        .peekable();
    let last = runs.peek().map_or("", |r| r.outcome.as_str());
    if matches!(last, "awaiting_approval" | "cancelled") {
        return None;
    }
    if runs.any(|r| r.outcome == "refused") {
        return Some(Lost::Refused);
    }
    Some(
        match task.status == "interrupted" || was_cut_off(arc, task, since_ms) {
            true => Lost::CutOff,
            false => Lost::Failed,
        },
    )
}

/// Whether a run that ended with `status` was stopped before it was done.
pub(crate) fn stopped_early(status: &str) -> bool {
    matches!(status, "loop_broken" | "budget_exceeded" | "timed_out")
}

/// Wakes the agent once about `task`, which isn't done and won't be tried again. `found` is what its
/// watch had to say, and `at_ms` tells its wakes apart.
pub(super) fn tell_lost(
    daemon: &Daemon,
    arc: &ArcStore,
    task: &ScheduledTask,
    at_ms: u64,
    found: &str,
    how: Lost,
) -> ouro_arc::Result<()> {
    let (id, title) = (&task.id, &task.title);
    let trust = resolve_task_trust(task);
    let read = match trust {
        Trust::Family => " Read it with `peek_session` before you do anything again.",
        _ => "",
    };
    let why = arc
        .latest_habit_receipt(id)?
        .map_or(String::new(), |r| match r.summary.trim() {
            // An error can name what a guest isn't shown.
            said if !said.is_empty() && !trust.is_guest() => format!(" Its last run: {said}"),
            _ => format!(" Its last run ended `{}`.", r.outcome),
        });
    let chat = reminder_target(task).map_or(String::new(), |(sense, chat)| {
        format!(
            "It was to reach {sense} conversation `{chat}`. It may be there all the same, so look \
             before you send it again.\n"
        )
    });
    let what_for = format!("\nWhat it was for:\n\n{found}{}", task.prompt.trim());
    let (told, prompt) = match how {
        Lost::CutOff => (
            format!("Cut off: {title}"),
            format!(
                "`{title}` ({id}) was cut off before it was done, and what it had to do won't be \
                 tried again by itself.{why}\nIt may already have done part of its work: what it \
                 did is in session `scheduled:{id}`.{read} If that work may be what stops the \
                 daemon, don't do that part again. Do what still matters, leave what is out of \
                 date, and tell whoever still waits.\n{chat}{what_for}"
            ),
        ),
        Lost::Failed => (
            format!("Not done: {title}"),
            format!(
                "`{title}` ({id}) didn't get done, and it won't be tried again by itself.{why}\n\
                 It may have done part of its work first: what it did is in session \
                 `scheduled:{id}`.{read} Do what still matters, leave what \
                 is out of date, and tell whoever still waits.\n{chat}{what_for}"
            ),
        ),
        Lost::Handed => (
            format!("Maybe not said: {title}"),
            format!(
                "`{title}` ({id}) was handed to its busy chat to say, and nothing shows that it was \
                 said. It won't be tried again by itself. Another wake may have told you already. \
                 If they still need it and don't have it, tell them.\n{chat}{what_for}"
            ),
        ),
        Lost::Refused => (
            format!("Not done: {id}"),
            format!(
                "Scheduled task `{id}` didn't get done, and it won't be tried again by itself. A \
                 model refused it, or refused to read what became of it. It may have done part of \
                 its work first. What it was for is left out here, because a model may \
                 refuse that again. If you know from elsewhere what is still \
                 owed, see to that another way, and tell whoever still waits.\n{chat}"
            ),
        ),
    };
    // The chat still waits for a job's news, so telling it is what settles this one too.
    let (target_sense, target_conversation_id) = match hand_off::is_of_one(id) {
        true => (
            task.target_sense.clone(),
            task.target_conversation_id.clone(),
        ),
        false => (None, None),
    };
    let notice = ScheduledTask {
        created_by_session: hand_off::notice_from(arc, task),
        target_sense,
        target_conversation_id,
        ..arc.wake_task(
            match how {
                Lost::Refused => format!("{LOST}{REFUSED}{id}-{at_ms}"),
                _ => format!("{LOST}{id}-{at_ms}"),
            },
            told,
            daemon.redactor().redact(&prompt),
            trust.as_str(),
            daemon.clock().now_ms(),
        )
    };
    wake_once(daemon, arc, &notice)
}

/// What [`tell_blocked`] tells of.
struct Blocked<'a> {
    /// Such as `habit`, and its id.
    what: (&'a str, &'a str),
    trust: Trust,
    created_by_session: Option<String>,
    next_ms: Option<u64>,
    /// See [`ArcStore::refused_in_a_row`].
    row: (usize, u64),
}

/// Wakes the agent privately, once for a whole row of refusals, about a repeating task or habit that
/// a model keeps refusing. Its words are left out, since they may be what was refused.
fn tell_blocked(daemon: &Daemon, arc: &ArcStore, blocked: Blocked<'_>) -> ouro_arc::Result<()> {
    let ((what, id), (times, first_ms)) = (blocked.what, blocked.row);
    let times = match times {
        1 => "a run".to_string(),
        n => format!("{n} runs"),
    };
    let next = blocked.next_ms.map_or_else(
        || "It has no next run.".to_string(),
        |at| format!("It runs again at {}.", format_iso8601_utc(at)),
    );
    let prompt = format!(
        "A model refused {times} of your {what} `{id}`, the first at {}, and none has ended normally \
         since. {next} You aren't woken about it \
         again until it has run normally and is then refused anew.\n\
         What it is for is left out here, because a model may refuse that again. Such a refusal can \
         be a mistake. Decide what becomes of it: leave it as it is, change or stop it, or see to \
         what it is for another way. {} If it writes in a chat, they may have been told there when \
         this began, so write to them only with something new that they need.",
        format_iso8601_utc(first_ms),
        hand_off::NOT_AGAIN,
    );
    let notice = ScheduledTask {
        created_by_session: blocked.created_by_session,
        ..arc.wake_task(
            format!("{LOST}{REFUSED}{id}-{first_ms}"),
            format!("Blocked: {id}"),
            daemon.redactor().redact(&prompt),
            blocked.trust.as_str(),
            daemon.clock().now_ms(),
        )
    };
    wake_once(daemon, arc, &notice)
}

/// Saves `notice`, unless it was already.
fn wake_once(daemon: &Daemon, arc: &ArcStore, notice: &ScheduledTask) -> ouro_arc::Result<()> {
    match arc.create_local_task(notice, None) {
        // The daemon stopped after it was made and before what it tells of was settled.
        Ok(_) | Err(ouro_arc::ArcError::AlreadyExists { .. }) => {}
        Err(e) => return Err(e),
    }
    daemon.mark_snapshots_dirty();
    Ok(())
}

const WAITING_FOR_CHAT: &str = "Waiting for the busy chat to send the reminder.";

fn handed_receipt_id(task_id: &str, due: u64) -> String {
    format!("rcpt-{task_id}-{due}-relay")
}

/// Why a reminder stops when its message to another agent may or may not have arrived.
const NO_PEER_RECEIPT: &str = "its message to the peer has no confirmed receipt";

/// How a run of a reminder with a delivery target settles.
enum ReminderVerdict {
    /// Delivered to its target.
    Delivered,
    /// The chat owns the send. Keep this occurrence claimed until its relay settles.
    Handed,
    /// The peer delivery journal now owns the retry and any private failure notice.
    Queued,
    /// The turn chose to send nothing, for this reason: a decision, so it is not run again.
    Rested(String),
    /// Cancelled (or taken over) while it ran: an explicit skip, so it is not run again.
    Skipped(String),
    /// Not delivered; it runs again at `at_ms`.
    Retry { at_ms: u64, why: String },
    /// Not delivered, and it won't run again; the diagnostic says why and what to do.
    Undelivered { why: String, diagnostic: String },
}

/// How a scheduled task's prompt starts, before its title.
const TASK_TITLE: &str = "[Scheduled Task: ";
/// What comes between its id and the time.
const TASK_TIME: &str = ")]\nTriggered at (UTC): ";

/// A scheduled task's prompt from its title on; any other prompt as it is.
pub(crate) fn from_title(prompt: &str) -> std::borrow::Cow<'_, str> {
    let title = prompt.strip_prefix(TASK_TITLE).and_then(|task| {
        let (named, rest) = task.split_once(TASK_TIME)?;
        Some((named.rsplit_once(" (id: ")?.0, rest))
    });
    match title {
        Some((title, rest)) => format!("{title}\n{rest}").into(),
        None => prompt.into(),
    }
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
    // The prompt is as old as this; what people said and what cards hold may have moved on. A first
    // look is to know neither.
    let dated = task
        .created_at_ms
        .filter(|_| !fresh_look::is_look(&task.id));
    let written = dated.map_or(String::new(), |at| {
        format!(
            "Prompt written at (UTC): {}. If a person or a card has said otherwise since, follow \
             that; before asking someone for something it names, check what they last said on it.\n",
            format_iso8601_utc(at)
        )
    });
    let look_first = match fresh_look::offered_to(&task.id) {
        true => format!("{}\n\n", fresh_look::LOOK_FIRST),
        false => String::new(),
    };
    format!(
        "{TASK_TITLE}{} (id: {}{TASK_TIME}{}\n\
         {written}{monitor}{target_line}{recent_lines}\n\
         {}\n\n{look_first}{TOOL_GAP_BRIEF}",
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
    let due = arc.habit_due(&rec, now_ms);
    let mut req = build_habit_prompt(&arc, &rec, &due, now_ms, trust);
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
    /// Whose day waits to be read back again ([`crate::heart::daily`]).
    daily: crate::heart::daily::Waiting,
    config: SchedulerConfig,
    events: Option<Arc<EventBus>>,
    reconciled: AtomicBool,
    /// Claims whose release failed, tried again each pass: until then their tasks look running.
    unreleased: Mutex<Vec<ClaimedScheduledTask>>,
    /// The due tasks and the due habits that wait for a credential.
    waiting: [Mutex<Option<CredentialWait>>; 2],
    /// When the last `state/` sweep ran ([`crate::heart::upkeep`]), in ms; 0 before the first.
    swept_at_ms: AtomicU64,
    /// When this last looked for finished cards nobody was told about, in ms. It counts from the
    /// first tick; 0 before that.
    untold_at_ms: AtomicU64,
    /// A due task let a person's turn get ready first, and is looked at again once that is over.
    held_back: AtomicBool,
    /// How long the due tasks and the due habits have been held back for people.
    holds: [Mutex<Option<Hold>>; 2],
    /// When this last saw to the update job, in ms; 0 before the first.
    update_job_at_ms: AtomicU64,
    /// The jobs that wait for a yes.
    asks: crate::heart::asks::Asks,
    /// Reads a GitHub REST path.
    pub(crate) github: fn(&str) -> std::result::Result<String, String>,
    /// Last GitHub check for pause closures. Local deadlines do not wait for this poll.
    checked_pauses_ms: AtomicU64,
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
        daemon.wakes.store(true, Ordering::SeqCst);
        Self {
            daemon,
            lanes,
            daily: Default::default(),
            config,
            events: None,
            reconciled: AtomicBool::new(false),
            unreleased: Mutex::default(),
            waiting: Default::default(),
            swept_at_ms: AtomicU64::new(0),
            untold_at_ms: AtomicU64::new(0),
            held_back: AtomicBool::new(false),
            holds: Default::default(),
            update_job_at_ms: AtomicU64::new(0),
            asks: Default::default(),
            github: crate::heart::notes::on_github,
            checked_pauses_ms: AtomicU64::new(0),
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
    /// the due scheduled tasks and habits, and takes the next step of reading the day back.
    pub fn tick(&self) -> TickReport {
        let mut report = self.tick_tasks(None);
        for (arc, due) in self.asks_due() {
            self.asks.work(&self.daemon, &arc, &self.lanes, &due);
        }
        self.poll_pause_issues(&mut report);
        self.tick_habits(None, &mut report);
        self.daemon.read_a_day_back(&self.lanes, &self.daily);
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
        self.went_on();
        self.sweep_state();
        self.went_on();
        let now_ms = self.daemon.clock().now_ms();
        self.start_auto_update(now_ms);
        let mut recovery_errors = Vec::new();
        if let Some(copies) = self.daemon.copies() {
            let ready = !self.daemon.is_paused() && self.held_up(1, now_ms).is_none();
            if let Err(error) = copies.take_in_watches(&self.daemon, ready) {
                recovery_errors.push(error.to_string());
            }
        }
        if !recovery_errors.is_empty() {
            return TickReport {
                errors: recovery_errors,
                ..TickReport::default()
            };
        }
        let monitors = crate::heart::monitors::scan(&self.daemon, now_ms);
        self.went_on();
        let mut report = TickReport {
            monitors_fired: monitors.fired,
            errors: monitors.errors,
            ..TickReport::default()
        };
        if let Some(arc) = self.ready(now_ms, &mut report) {
            // The live task loop handles deadlines itself, independently of GitHub. A
            // deterministic tick instead stages its questions for the following pass.
            if start.is_some() {
                self.check_pauses(&arc, now_ms, false, &mut report);
            }
            self.tell_writers();
            self.run_tasks(&arc, now_ms, start, &mut report);
            if start.is_none() {
                self.check_pauses(&arc, now_ms, false, &mut report);
            }
        } else {
            self.waits(TASKS, None);
        }
        self.went_on();
        report
    }

    /// The scheduler got through a step of its round. On a Mac short of memory a whole round can
    /// take minutes, and a minder takes a scheduler that stands still for a frozen daemon.
    fn went_on(&self) {
        self.daemon.progress.ticked(self.daemon.clock().now_ms());
        self.daemon.progress.moved();
    }

    /// Tells sessions on other machines how the messages that came back here ended, on a thread of
    /// its own: a machine can take minutes to answer.
    fn tell_writers(&self) {
        if !self.daemon.held_messages().has_news() {
            return;
        }
        let daemon = self.daemon.clone();
        std::thread::spawn(move || {
            if let Err(error) = daemon.held_messages().tell_writers(&daemon) {
                let now_ms = daemon.clock().now_ms();
                let name = "returned_message_untold";
                daemon.telemetry_sink().emit(
                    TelemetryEvent::new("scheduler", name, Level::Error, now_ms)
                        .attr("error", error),
                );
            }
        });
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

    /// Since when the due tasks or habits let people's turns get ready first, if they still do.
    /// Ask only when some are due and their model can be asked: other time isn't waiting for people.
    fn holds(&self, which: usize, now_ms: u64) -> Option<u64> {
        let mut hold = (self.holds[which].lock()).unwrap_or_else(PoisonError::into_inner);
        *hold = (self.person_first()).then(|| Hold::look(*hold, now_ms));
        hold.map(|h| h.since_ms)
            .filter(|since| now_ms - since < LATE_ENOUGH_MS)
    }

    /// None of the due tasks or habits waits for a person now, so the next that does starts anew.
    fn holds_nothing(&self, which: usize) {
        *(self.holds[which].lock()).unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The due tasks that let a person's turn get ready first. A reminder that writes to someone
    /// keeps to its time, unless that has passed. News of a job has no time to keep.
    fn held_back(&self, arc: &ArcStore, tasks: &[ScheduledTask], now_ms: u64) -> Vec<String> {
        let keeps_time = |t: &ScheduledTask, due: u64| {
            reminder_target(t).is_some()
                && now_ms.saturating_sub(due) < LATE_ENOUGH_MS
                && !crate::heart::hand_off::is_of_one(&t.id)
                && crate::heart::monitors::of(arc, &t.id).is_none()
        };
        let held = tasks.iter().filter(|t| {
            t.enabled
                && t.status == "active"
                && (t.next_run_ms).is_some_and(|due| due <= now_ms && !keeps_time(t, due))
        });
        let held: Vec<String> = held.map(|t| t.id.clone()).collect();
        if held.is_empty() {
            self.holds_nothing(TASKS);
            return held;
        }
        if self.holds(TASKS, now_ms).is_none() {
            return Vec::new();
        }
        if !self.held_back.swap(true, Ordering::SeqCst) {
            self.emit(
                TelemetryEvent::new("scheduler", "person_first", Level::Debug, now_ms)
                    .attr("tasks", held.len() as u64),
            );
        }
        held
    }

    /// At most once an hour, deletes week-old shell overflow logs and cuts oversized log files
    /// in `state/` ([`crate::heart::upkeep`]) and removes what the commands of turns that are over
    /// left, so nothing the bundle leaves behind grows forever. It also moves what older versions
    /// kept elsewhere to where it is read now, old asks onto cards among it, and reports returned
    /// messages whose approval nobody answered ([`crate::hands::held`]).
    fn sweep_state(&self) {
        const EVERY_MS: u64 = 60 * 60 * 1000;
        let now_ms = self.daemon.clock().now_ms();
        let last = self.swept_at_ms.load(Ordering::SeqCst);
        let hourly = last == 0 || now_ms.saturating_sub(last) >= EVERY_MS;
        // Look up the release hourly. A server that was busy or still cold can switch on
        // a later tick, without another network lookup or blocking a turn.
        if self.daemon.mcp_tools().update_due(hourly) {
            let daemon = Arc::clone(&self.daemon);
            std::thread::spawn(move || {
                let root = daemon.bundle().root();
                let turn = turn_of(daemon.copies(), root, "mcp-updates");
                daemon.mcp_tools().check_updates(hourly, turn);
            });
        }
        if !hourly {
            return;
        }
        self.swept_at_ms.store(now_ms.max(1), Ordering::SeqCst);
        let now = std::time::UNIX_EPOCH + Duration::from_millis(now_ms);
        let root = self.daemon.bundle().root();
        let swept = crate::heart::upkeep::sweep(root, now);
        let folded = self.daemon.put_old_asks_on_cards();
        drop(self.daemon.finish_old_asks());
        let (mut cares_moved, mut cares_error) = (0, None);
        if bundle_db_path(root).exists() {
            match self.daemon.arc_store() {
                Ok(arc) => {
                    self.daemon.end_unwanted_commands(&arc);
                    (cares_moved, cares_error) =
                        super::cares::move_to_page(&arc, root, &format_iso8601_utc(now_ms));
                    let held = self.daemon.held_messages();
                    if let Err(error) = held.report_unanswered(&arc, root, now_ms) {
                        let name = "returned_messages_not_checked";
                        self.emit(
                            TelemetryEvent::new("scheduler", name, Level::Error, now_ms)
                                .attr("error", error),
                        );
                    }
                }
                Err(e) => cares_error = Some(e.to_string()),
            }
        }
        if let Some(error) = cares_error {
            self.emit(
                TelemetryEvent::new("scheduler", "old_cares_not_moved", Level::Warn, now_ms)
                    .attr("error", error),
            );
        }
        let moved = folded + cares_moved > 0;
        if moved {
            self.daemon.mark_snapshots_dirty();
        }
        if swept != crate::heart::upkeep::Swept::default() || moved {
            self.emit(
                TelemetryEvent::new("scheduler", "state_swept", Level::Info, now_ms)
                    .attr("overflow_removed", swept.overflow_removed as u64)
                    .attr("logs_cut", swept.logs_cut as u64)
                    .attr("bytes_freed", swept.bytes_freed)
                    .attr("promises_folded", folded as u64)
                    .attr("cares_moved", cares_moved as u64),
            );
        }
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
        // Reconcile any tasks left in `"running"` by a prior crashed process once per instance.
        if !self.reconciled.swap(true, Ordering::SeqCst) {
            match arc.reconcile_interrupted_scheduled_tasks() {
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
            self.went_on();
        }
        if let Err(e) = self.daemon.start_family_reviews(arc, now_ms) {
            report.errors.push(e.to_string());
        }
        // Not at the start: copies that start together would each tell them, not knowing yet of
        // the other.
        let looked = self.untold_at_ms.load(Ordering::SeqCst);
        if looked == 0 {
            self.untold_at_ms.store(now_ms.max(1), Ordering::SeqCst);
            // A copy that has been up for long may be about to take up one of these.
            if let Err(e) = self.daemon.tell_copies_what_is_on(arc, now_ms) {
                report.errors.push(e.to_string());
            }
        } else if now_ms.saturating_sub(looked) >= super::untold::LOOK_EVERY_MS {
            self.untold_at_ms.store(now_ms, Ordering::SeqCst);
            if let Err(e) = self.daemon.tell_of_finished_cards(arc, now_ms) {
                report.errors.push(e.to_string());
            }
            if let Err(e) = self.daemon.keep_checking_cards(arc, now_ms) {
                report.errors.push(e.to_string());
            }
            if let Err(e) = self.daemon.go_on_with_left_steps(arc, now_ms) {
                report.errors.push(e.to_string());
            }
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
        let elsewhere = arc.elsewhere();
        let foreign_return = |task: &ScheduledTask| {
            task.id.starts_with(MOVED_ON) && elsewhere(task.machine_id.as_deref())
        };
        let tasks: Vec<_> = tasks
            .into_iter()
            .filter(|task| !foreign_return(task))
            .collect();
        let mut due = 0;
        for task in &tasks {
            self.went_on();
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
            self.holds_nothing(TASKS);
            return;
        }

        // A copied database also has another machine's watches, its handed-off jobs and what those
        // go on by.
        let other_tasks: Vec<_> = tasks
            .iter()
            .filter(|t| elsewhere(t.machine_id.as_deref()))
            .cloned()
            .collect();
        let mut kept_elsewhere = match hand_off::owned(arc, &other_tasks) {
            Ok(ids) => ids,
            Err(e) => {
                report.errors.push(e.to_string());
                return;
            }
        };

        let kept = other_tasks
            .into_iter()
            .filter(|t| hand_off::keeps_record(arc, &t.id));
        kept_elsewhere.extend(kept.map(|t| t.id));
        // Those never run here, so none of them waits for a person here either.
        let tasks: Vec<_> = tasks
            .into_iter()
            .filter(|t| !kept_elsewhere.contains(&t.id))
            .collect();

        // Every copy of the agent has its tasks: one of them runs each.
        let copies = self.daemon.copies();
        let max_runs = self.config.max_runs_per_tick.max(1);
        let mut runs = 0usize;
        // A task is claimed once a pass: one released because its session is busy is still due.
        let mut seen_task_ids: Vec<String> = Vec::new();
        while runs < max_runs {
            self.went_on();
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return;
            }
            // Asked again before each run: the one before may have taken a while.
            let mut skipped_task_ids = seen_task_ids.clone();
            let held = self.held_back(arc, &tasks, now_ms);
            skipped_task_ids.extend(kept_elsewhere.iter().cloned());
            // A returned message stays with its delivery evidence, even in a copied database.
            // Questions arriving after the readiness check wait for the next pass.
            let not_here = |task: &ScheduledTask| {
                foreign_return(task)
                    || task.id.starts_with(habit_pause::PREFIX) && !tasks.contains(task)
            };
            let left = copies.map_or(Ok(Vec::new()), |c| {
                c.take_in_tasks()?;
                c.tasks_to_leave_where(|task| held.contains(&task.id) || not_here(task))
            });
            skipped_task_ids.extend(held);
            match left {
                Ok(ids) => skipped_task_ids.extend(ids),
                Err(e) => {
                    report.errors.push(e.to_string());
                    return;
                }
            }
            self.went_on();
            let claimed_at_ms = self.daemon.clock().now_ms();
            let claim_token = format!("sched-{claimed_at_ms}-{}", random_hex(&OsRng, 4));
            // A fresh claim time must not admit work outside this pass's admission checks.
            let eligible = |task: &ScheduledTask| {
                task.next_run_ms.is_some_and(|due| due <= now_ms)
                    && !skipped_task_ids.contains(&task.id)
                    && !not_here(task)
            };
            let mut claimed =
                match arc.claim_due_scheduled_task_where(claimed_at_ms, &claim_token, eligible) {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        report.errors.push(e.to_string());
                        break;
                    }
                };

            let now_ms = claimed_at_ms;
            let run_session = format!("scheduled:{}", claimed.task.id);
            let occurrence_ms = claimed.task.next_run_ms.unwrap_or(now_ms);
            let run_key = crate::heart::copies::task_run(&claimed.task.id, occurrence_ms);
            seen_task_ids.push(claimed.task.id.clone());
            let waits_for_answer = !claimed.task.one_shot
                && match crate::heart::asks::waits_for(arc, &claimed.task.id, now_ms) {
                    Ok(waiting) => waiting.is_some(),
                    Err(error) => {
                        report.errors.push(error.to_string());
                        true
                    }
                };
            // The previous daemon can still own the sender while the new one starts.
            if self.daemon.is_session_taken(&claimed.task.session()) || waits_for_answer {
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
    /// confirming it. The relay already wakes the agent about an omission or doubtful send, so
    /// that is only reported here. One given up before it settled the line told nobody, and the
    /// agent is woken.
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
        if !reclaimed && self.daemon.is_session_taken(&task.session()) {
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
        let handoffs = arc.reminder_handoffs(&run)?;
        let Some(relay) = handoffs.outcome else {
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
            arc.record_scheduled_receipt(&run, &receipt, false, None)?;
            return Ok(true);
        }
        let delivered = relay == ReminderRelay::Delivered;
        let submitted = relay == ReminderRelay::Submitted;
        let diagnostic = format!(
            "Reminder `{}` ({}) was handed to {sense} conversation `{chat}`, but its delivery \
             was not confirmed. Check that conversation before sending it again.",
            task.title, task.id
        );
        if delivered {
            receipt.outcome = "completed".into();
            receipt.summary = "The chat has the reminder.".into();
        } else if submitted {
            receipt.outcome = "submitted".into();
            receipt.summary =
                "The relay queued the reminder; the receiver has not confirmed delivery.".into();
        } else {
            receipt.outcome = "undelivered".into();
            receipt.summary = truncate_summary(&format!("Not delivered: {diagnostic}"));
        }
        let held =
            |t: ScheduledTask| t.status == "running" && t.claim_token.as_deref() == Some(claim);
        if !delivered
            && handoffs.untold
            && (arc.get_scheduled_task(&task.id)?).is_some_and(|t| held(t.body))
        {
            if hand_off::goes_on_board(arc, &task.id) {
                let now = self.daemon.clock().now_ms();
                if let Err(e) = hand_off::wake_lost(arc, &task.id, now) {
                    report.errors.push(e);
                }
            } else if !tells_of_lost(&task.id) {
                let found = crate::heart::monitors::of(arc, &task.id).and_then(|m| {
                    let wake = m.wake.as_ref()?;
                    Some(crate::heart::monitors::found_lines(&m, wake, &task.id))
                });
                let found = found.unwrap_or_default();
                // It isn't settled when this fails, so the next pass tells of it.
                tell_lost(&self.daemon, arc, task, due, &found, Lost::Handed)?;
            }
        }
        if !arc.finish_handed_reminder(claim, &receipt)? {
            return Ok(true);
        }
        self.daemon.mark_snapshots_dirty();
        let now = self.daemon.clock().now_ms();
        if !delivered && !submitted {
            self.emit(
                TelemetryEvent::new("scheduler", "reminder_delivery_failed", Level::Error, now)
                    .attr("task_id", task.id.as_str())
                    .attr("target_sense", sense)
                    .attr("conversation_id", chat)
                    .attr("diagnostic", diagnostic.as_str()),
            );
            report.errors.push(diagnostic);
        }
        let mut event =
            json!({"task_id": task.id, "outcome": receipt.outcome, "delivered": delivered});
        if submitted {
            event["submission"] = json!("relay_queued");
        }
        self.publish_event("scheduler_task_settled", event, now);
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
                .attr("session_id", claimed.task.session()),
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
                    let released = arc.release_scheduled_task_claim(&claimed);
                    report.errors.extend(released.err().map(|e| e.to_string()));
                    return false;
                }
            }
        }
        let _review = if claimed.task.id.starts_with(habit_pause::PREFIX) {
            self.daemon.refresh_bundle();
            match habit_pause::retire_if_stale(arc, &mut claimed, self.daemon.copies().is_some()) {
                Ok(false) => {
                    let Some(review) = habit_pause::Review::begin(arc, &claimed) else {
                        self.leave_busy(arc, &claimed, now_ms, report);
                        return false;
                    };
                    Some(review)
                }
                Ok(true) => return false,
                Err(e) => {
                    report.errors.push(e.to_string());
                    let released = arc.release_scheduled_task_claim(&claimed);
                    report.errors.extend(released.err().map(|e| e.to_string()));
                    return false;
                }
            }
        } else {
            None
        };
        // A peer that changed its key since the task was made is reached at its DID now.
        let root = self.daemon.bundle().root();
        let address = |conv: &str| BundleFriends::new(root).current_did(conv);
        if let Some(conv) = &mut claimed.task.target_conversation_id
            && let Some(now) = address(conv.trim())
        {
            *conv = now;
        }
        let run_session = claimed.task.session();
        let occurrence_ms = claimed.task.next_run_ms.unwrap_or(now_ms);
        let target = reminder_target(&claimed.task)
            .map(|(sense, conv)| (sense.to_string(), conv.to_string()));
        let monitor = crate::heart::monitors::of(arc, &claimed.task.id);
        // A job's own watch or one-time task starts no turn of its own: the job goes on with it.
        let words = match &monitor {
            Some(m) => m.wake.as_ref().map(|wake| {
                let said = crate::heart::monitors::wake_lines(m, wake, &claimed.task.id);
                format!("{said}{}", claimed.task.prompt.trim())
            }),
            None => Some(format!(
                "Your one-time task `{}`, {}, is due:\n{}",
                claimed.task.id, claimed.task.title, claimed.task.prompt
            )),
        };
        let woke = words.map_or(Ok(None), |words| {
            hand_off::woke(arc, &claimed.task, &self.daemon.redactor().redact(&words))
        });
        match woke {
            Ok(Some(summary)) => {
                let receipt = HabitReceipt::new(
                    format!(
                        "rcpt-{}-{now_ms}-{}",
                        claimed.task.id,
                        random_hex(&OsRng, 4)
                    ),
                    claimed.task.id.clone(),
                    "scheduled_task",
                    now_ms,
                    "completed",
                    0,
                    summary,
                    false,
                );
                let key = occurrence_key(arc, &run_session, occurrence_ms);
                if let Err(e) = arc.record_scheduled_receipt(&key, &receipt, false, None) {
                    report.errors.push(e.to_string());
                }
                let (id, claim) = (&claimed.task.id, &claimed.claim_token);
                if let Err(e) = arc.complete_scheduled_task(id, claim, "completed") {
                    report.errors.push(e.to_string());
                }
                self.daemon.mark_snapshots_dirty();
                report.tasks_ran.push(claimed.task.id);
                return true;
            }
            Ok(None) => {}
            Err(e) => report.errors.push(e),
        }
        // A wake that no chat waits for and that was cut off: the scan runs it again, or tells of it.
        let scan_has_it = monitor.is_some() && target.is_none();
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
        let cut_off =
            !claimed.task.id.starts_with(REFUSAL) && was_cut_off(arc, &claimed.task, wake_ms);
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
        let watched = monitor.and_then(|m| m.wake.clone().map(|wake| (m, wake)));
        let monitor = watched
            .as_ref()
            .map(|(m, wake)| {
                let mut said = crate::heart::monitors::wake_lines(m, wake, &claimed.task.id);
                if let Some(session) = &claimed.task.created_by_session {
                    said.push_str(&format!("It was started in session `{session}`.\n"));
                }
                said
            })
            .or_else(|| job.as_ref().map(|job| job.answers(&claimed.task.id)))
            .unwrap_or_else(|| {
                let slower = slower_than_set(arc, &run_session, &claimed.task.schedule, now_ms);
                slower + &blocked_before(arc, &claimed.task.id)
            });
        let prompt = build_scheduled_task_prompt(
            &claimed.task,
            now_ms,
            // Nobody knows whether one that was cut off delivered it.
            if cut_off { 1 } else { attempt },
            recent.as_deref(),
            &format!("{}{monitor}", if cut_off { MAY_HAVE_ACTED } else { "" }),
        );
        let mut req = TurnRequest::new(&run_session, &prompt);
        req.lane = scheduler_lane(&self.daemon);
        req.trust = resolve_task_trust(&claimed.task);
        req.transport = Some("scheduler".into());
        req.clean_context = claimed.task.id.starts_with(REFUSAL);
        req.expects_result = job.is_some() || fresh_look::is_look(&claimed.task.id);
        // Its own name, not the session's, so the scheduler knows a run cut off for its own.
        let key = occurrence_key(
            arc,
            &format!("scheduled:{}", claimed.task.id),
            occurrence_ms,
        );
        req.inbound_key = Some(key.clone());

        let back = self.daemon.held_messages();
        let run = match back.begin(arc, &claimed.task.id, &run_session, false, now_ms) {
            Ok(Some(run)) => run,
            other => {
                report.errors.extend(other.err().map(|e| e.to_string()));
                self.leave_busy(arc, &claimed, now_ms, report);
                return false;
            }
        };
        let mut no_model = false;
        // What a handed-off job wrote, whole: its receipt keeps only the start.
        let mut wrote = None;
        let mut failed = None;
        let mut no_result = false;
        let (mut category, mut tried) = (None, Vec::new());
        // Its turn has ended, so its receipt closes it. One still in progress isn't over.
        let mut finished = false;
        let mut ended = None;
        let (mut outcome_str, steps, mut summary, paid_turn, delivered, waiting_on) = match self
            .daemon
            .try_run_scheduled_turn_arc(&req, self.lanes.executor(req.lane))
        {
            Ok(Some(r)) => {
                finished = r.status != "in_progress";
                if stopped_early(&r.status) {
                    ended = Some(json!({
                        "status": r.status,
                        "text": self.daemon.redactor().redact(&r.text),
                    }));
                }
                let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                let paid = report_is_paid_turn(&r);
                category.clone_from(&r.refusal_code);
                tried = hand_off::redacted(r.models_tried.clone(), &self.daemon.redactor());
                if job.is_some() && r.status != "duplicate" {
                    wrote = Some(self.daemon.redactor().redact(&r.text));
                }
                let waiting_on = r
                    .approval
                    .as_ref()
                    .and_then(|a| a.get("tool"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if r.status == "completed"
                    && let Err(error) = crate::senses::peers::wake_finished(arc, &claimed.task)
                {
                    report.errors.push(error.to_string());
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
                let _ = back.end(arc, &claimed.task.id, &run_session, run, None, now_ms);
                self.leave_busy(arc, &claimed, now_ms, report);
                return false;
            }
            Err(e @ DaemonError::HistoryBusy { .. }) => {
                let kept = back.end(arc, &claimed.task.id, &run_session, run, None, now_ms);
                report.errors.extend(kept.err().map(|e| e.to_string()));
                self.put_off(&run_session, &e, report);
                self.release(arc, &claimed, report);
                return false;
            }
            Err(e) => {
                no_result = matches!(&e, DaemonError::Turn(TurnError::NoResult(_)));
                let err_msg = self.daemon.redactor().redact(&e.to_string());
                report.errors.push(err_msg.clone());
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
        let held_ended = (outcome_str == "completed" && waiting_on.is_none()).then(|| {
            let rested = arc.get_side_effect(&format!("rest:{key}")).ok().flatten();
            let why = rested.and_then(|r| Some(r.receipt?["reason"].as_str()?.to_string()));
            why.unwrap_or_else(|| summary.clone())
        });
        let kept = back.end(
            arc,
            &claimed.task.id,
            &run_session,
            run,
            held_ended.as_deref(),
            finished_ms,
        );
        if waiting_on.is_some() {
            let kept = held::waits(arc, &claimed.task.id, &run_session, finished_ms);
            report.errors.extend(kept.err().map(|e| e.to_string()));
        }
        report.errors.extend(kept.err().map(|e| e.to_string()));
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
        let backoff = |outcome: &str| {
            // One tried until it has run waits the longest: it may be what stops the daemon.
            if outcome == GIVEN_UP && tells_of_lost(&claimed.task.id) {
                return REMINDER_RETRY_BACKOFF_MS.last().copied();
            }
            let tried = attempt.saturating_sub(1) as usize;
            let usual = REMINDER_RETRY_BACKOFF_MS.get(tried).copied();
            usual.or_else(|| match outcome {
                "failed" => until_heard(arc, &claimed.task.id, &key, attempt),
                _ => None,
            })
        };
        // The turn may still name it by the DID its notes hold.
        let is_there = |(to_sense, to): (&str, &str), sense: &str, conv: &str| {
            to_sense == sense && (to == conv || address(to).is_some_and(|now| now == conv))
        };
        let wrote_in = |sense: &str, conv: &str| {
            (delivered.iter())
                .any(|d: &Delivered| is_there((&d.sense, &d.conversation_id), sense, conv))
        };
        let sends_to_target: Vec<_> = target
            .iter()
            .filter(|_| !handed)
            .flat_map(|(sense, conv)| {
                delivered.iter().filter(|d| {
                    // The turn may still name it by the DID its notes hold.
                    d.is_to(sense, conv)
                        || address(&d.conversation_id)
                            .is_some_and(|now| d.sense == *sense && now == *conv)
                })
            })
            .collect();
        // The chat has it now, and may decide to say nothing.
        let in_chat = |sense: &str, conv: &str| {
            super::began_by_itself(&run_session)
                && (self.daemon.saved_turn_handed(&run_session, &key).iter())
                    .any(|(s, c)| is_there((s, c), sense, conv))
        };
        let verdict = target.as_ref().map(|(sense, conv)| {
            if !handed && (wrote_in(sense, conv) || in_chat(sense, conv)) {
                return ReminderVerdict::Delivered;
            }
            // A handed reminder settles with the chat that took it, whatever else the run sent.
            if !handed && sense == "a2a" {
                let sent = match self.daemon.sense_host() {
                    Some(host) => host.peer_submission(&key, Some(conv)),
                    None => arc.peer_submission(&key, Some(conv), &[]),
                };
                match sent {
                    Ok(Some(ouro_arc::SideEffectStatus::Receipt)) => return ReminderVerdict::Delivered,
                    Ok(Some(ouro_arc::SideEffectStatus::Attempted)) => return ReminderVerdict::Queued,
                    Ok(Some(ouro_arc::SideEffectStatus::Unknown)) => return ReminderVerdict::Undelivered {
                        why: NO_PEER_RECEIPT.into(),
                        diagnostic: format!(
                            "Nothing confirms that the message reminder `{}` sent to `{conv}` arrived. \
                             The reminder won't send another, which could deliver it twice. Check \
                             with them before you send it again.",
                            claimed.task.id
                        ),
                    },
                    // Nothing went, so the reminder's own retries carry on.
                    Ok(None | Some(ouro_arc::SideEffectStatus::Cleared)) => {}
                    Err(_) => return ReminderVerdict::Undelivered {
                        why: NO_PEER_RECEIPT.into(),
                        diagnostic: "Check the peer delivery journal before sending again. The reminder won't start another send.".into(),
                    },
                }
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
                    diagnostic: format!(
                        "The model refused this reminder, so nobody has seen to it. Check what is \
                         still owed, and see to that another way. {}",
                        hand_off::NOT_AGAIN
                    ),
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
                (None, GIVEN_UP) => format!("whether it was sent isn't known: {summary}"),
                (None, other) => {
                    format!("the turn ended `{other}` without a successful `send_message`")
                }
            };
            let backoff = backoff(&outcome_str);
            match backoff {
                Some(wait_ms) if waiting_on.is_none() => ReminderVerdict::Retry {
                    at_ms: finished_ms.saturating_add(wait_ms),
                    why,
                },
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
                        let reached = match cut_off {
                            true => "was cut off earlier and may or may not have reached",
                            false => "was not delivered to",
                        };
                        format!(
                            "Reminder `{title}` ({id}) {reached} {sense} conversation `{conv}`: \
                             {why}. {asked} `ouro-v2 approvals`; the reminder will not run again \
                             on its own."
                        )
                    } else if cut_off || outcome_str == GIVEN_UP {
                        format!(
                            "Reminder `{title}` ({id}) may or may not have reached {sense} \
                             conversation `{conv}`: {why}. Check that chat before it is sent again."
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
        let relay_only =
            !sends_to_target.is_empty() && sends_to_target.iter().all(|d| d.relay_queued());
        let task_outcome = match verdict {
            Some(ReminderVerdict::Delivered) if relay_only => {
                outcome_str = "submitted".into();
                summary = "The relay queued the reminder; delivery is unconfirmed.".into();
                "submitted".into()
            }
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
            summary = truncate_summary(&match outcome_str.as_str() {
                GIVEN_UP => why.clone(),
                _ if why == NO_PEER_RECEIPT => format!("Not confirmed: {why}."),
                _ if cut_off => format!(
                    "An earlier run was cut off and may have sent it. This one didn't: {why}."
                ),
                _ => format!("Not delivered: {why}."),
            });
        }
        if let Some(ReminderVerdict::Rested(reason)) = &verdict {
            outcome_str = "rested".into();
            let why = Some(reason.as_str()).filter(|why| !why.is_empty());
            summary = truncate_summary(&format!("Not sent: {}", why.unwrap_or("no reason given")));
        }
        if matches!(verdict, Some(ReminderVerdict::Queued)) {
            outcome_str = "queued".into();
            summary = "Waiting for peer delivery. The sender owns retries and will report failure privately.".into();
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
            summary.clone(),
            paid_turn,
        );
        if let Err(e) = arc.record_scheduled_receipt(&key, &receipt, finished, ended.as_ref()) {
            report.errors.push(e.to_string());
            if handed {
                self.release(arc, &claimed, report);
            }
        }
        // It isn't done, and the agent is woken to hear so once it won't run again. A handed-off
        // job says so itself, and of the first look at what it made. A job's wake is left to the
        // board, unless it was cut off. A peer's warning is given again while it holds, and messages
        // that failed stay owed.
        let id = &claimed.task.id;
        let refused = outcome_str == "refused";
        // One somebody stopped isn't lost.
        let unsent = matches!(verdict, Some(ReminderVerdict::Undelivered { .. }))
            && waiting_on.is_none()
            && !refused
            && outcome_str != "cancelled";
        let failed_or_early = task_outcome == "failed" || stopped_early(&task_outcome);
        let told_elsewhere =
            hand_off::goes_on_board(arc, id) || claimed.task.peer_warnings.is_some() || unanswered;
        let lost = if !claimed.task.one_shot
                || job.is_some()
                || fresh_look::is_look(id)
                || scan_has_it
                // The next look at the cards tries again, and counts how often.
                || super::left::is_turn(id)
        {
            None
        } else if let Some(tells_of) = id.strip_prefix(LOST) {
            // A model wouldn't read what was lost, so the agent hears of it without its words.
            (refused && !told_elsewhere && !tells_of.starts_with(REFUSED)).then_some(Lost::Refused)
        } else if tells_of_lost(id) {
            None
        } else if task_outcome == GIVEN_UP || (cut_off && (failed_or_early || unsent)) {
            Some(Lost::CutOff)
        } else if told_elsewhere {
            None
        } else if refused {
            Some(Lost::Refused)
        } else {
            (failed_or_early || unsent).then_some(Lost::Failed)
        };
        let (target_sense, target_conv) = target.clone().unwrap_or_default();
        let refusal = (outcome_str == "refused").then(|| hand_off::Refusal {
            model: (self.daemon.live_lanes().agent.lane(req.lane).model.clone())
                .unwrap_or_default(),
            category,
            tried,
        });
        let in_its_chat = |refusal: &hand_off::Refusal| {
            let Some(host) = self.daemon.sense_host() else {
                return false;
            };
            let (task, why) = (&claimed.task, (key.as_str(), refusal, false));
            let redactor = self.daemon.redactor();
            hand_off::tell_refused(&host, arc, &redactor, task, None, why, finished_ms)
                .unwrap_or_else(|e| {
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "refused_reminder_not_told",
                            Level::Error,
                            finished_ms,
                        )
                        .attr("task_id", claimed.task.id.as_str())
                        .attr("error", e),
                    );
                    false
                })
        };
        let tell = || {
            let still_on = |t: ScheduledTask| {
                t.status == "running" && t.claim_token.as_ref() == Some(&claimed.claim_token)
            };
            let task = arc.get_scheduled_task(&claimed.task.id)?;
            if !task.is_some_and(|t| still_on(t.body)) {
                return Ok(());
            }
            if let Some(refusal) = refusal.as_ref().filter(|_| !claimed.task.one_shot) {
                let row = arc.refused_in_a_row(id)?.unwrap_or((1, finished_ms));
                if row.0 == 1 {
                    // Without a chat to miss it, its next run reads that this one was refused.
                    let missed = chat_target(&claimed.task).is_some_and(|(s, c)| {
                        let handed = self.daemon.saved_turn_handed(&run_session, &key);
                        !wrote_in(s, c) && !handed.iter().any(|(to, id)| is_there((to, id), s, c))
                    });
                    if !missed || in_its_chat(refusal) {
                        return Ok(());
                    }
                }
                let blocked = Blocked {
                    what: ("repeating task", id),
                    trust: resolve_task_trust(&claimed.task),
                    created_by_session: hand_off::notice_from(arc, &claimed.task),
                    next_ms: next_run(&claimed.task),
                    row,
                };
                return tell_blocked(&self.daemon, arc, blocked);
            }
            let Some(how) = lost else {
                return Ok(());
            };
            let found = watched.as_ref().map(|(monitor, wake)| {
                crate::heart::monitors::found_lines(monitor, wake, &claimed.task.id)
            });
            let found = found.unwrap_or_default();
            let first = id.strip_prefix(LOST).and_then(|of| of.rsplit_once('-'));
            let first = first.map_or(Ok(None), |(first, _)| arc.get_scheduled_task(first))?;
            // Once it had written there, they have what it was for.
            let wrote = matches!(verdict, Some(ReminderVerdict::Delivered));
            if let (Some(refusal), Lost::Refused, None, false) = (&refusal, how, &first, wrote)
                && in_its_chat(refusal)
            {
                // A second turn would tell them twice.
                return Ok(());
            }
            let task = first.map_or_else(|| claimed.task.clone(), |rec| rec.body);
            tell_lost(&self.daemon, arc, &task, occurrence_ms, &found, how)
        };
        let mut retry_at_ms = None;
        let mut diagnostic = None;
        match &verdict {
            Some(ReminderVerdict::Handed) => {}
            Some(ReminderVerdict::Queued) => {
                // The one-shot is finished, not the send. Its receipt above says queued.
                if let Err(e) =
                    arc.complete_scheduled_task(&claimed.task.id, &claimed.claim_token, "completed")
                {
                    report.errors.push(e.to_string());
                }
            }
            Some(ReminderVerdict::Skipped(status)) => {
                self.emit(
                    TelemetryEvent::new("scheduler", "reminder_skipped", Level::Info, finished_ms)
                        .attr("task_id", claimed.task.id.as_str())
                        .attr("attempt", attempt)
                        .attr("status", status.as_str()),
                );
            }
            Some(ReminderVerdict::Retry { at_ms, why }) => {
                match arc.retry_scheduled_task(&claimed.task.id, &claimed.claim_token, *at_ms) {
                    Ok(true) => {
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
                    // Cancelled between the check and the retry: nothing left to run.
                    Ok(false) => {}
                    Err(e) => report.errors.push(e.to_string()),
                }
            }
            Some(ReminderVerdict::Undelivered {
                diagnostic: text, ..
            }) => {
                // One held for approval may still tell them once it is decided.
                if waiting_on.is_none()
                    && lost.is_none()
                    && let Err(e) = hand_off::wake_lost(arc, &claimed.task.id, finished_ms)
                {
                    report.errors.push(e);
                }
                let settled = match tell() {
                    Ok(()) => arc
                        .complete_scheduled_task(
                            &claimed.task.id,
                            &claimed.claim_token,
                            "undelivered",
                        )
                        .map(|_| ()),
                    // Still due, so the next pass tells of it.
                    Err(e) => {
                        report.errors.push(e.to_string());
                        arc.release_scheduled_task_claim(&claimed).map(|_| ())
                    }
                };
                if let Err(e) = settled {
                    report.errors.push(e.to_string());
                }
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
                let given_up = task_outcome == GIVEN_UP && job.is_none() && !scan_has_it;
                let failed_once = task_outcome == "failed" && !no_result;
                // The next look at the cards starts another of these, and counts it.
                let here = claimed.task.one_shot && !super::left::is_turn(&claimed.task.id);
                let again = (here && (given_up || failed_once))
                    .then(|| backoff(&task_outcome))
                    .flatten();
                let again = out_wait_ms
                    .or(again)
                    .map(|wait_ms| finished_ms.saturating_add(wait_ms));
                let (id, claim) = (&claimed.task.id, &claimed.claim_token);
                let held = waiting_on.is_some();
                if let Some(job) = &job {
                    let stopped = match (failed, &waiting_on, outcome_str.as_str()) {
                        (Some(why), ..) => Some(why),
                        (_, Some(_), _) | (_, _, "completed") => None,
                        (_, _, other) => Some(format!("its turn ended `{other}`")),
                    };
                    let waits = stopped.is_none() && waiting_on.is_some();
                    let went = Went {
                        key: &key,
                        text: wrote.as_deref(),
                        stopped,
                        refused: refusal.clone(),
                        waits,
                        again: again.is_some(),
                    };
                    report
                        .errors
                        .extend(hand_off::went(arc, id, job, went).err());
                }
                // The wake of a job no chat waits for: only the board is left to say so.
                if verdict.is_none()
                    && again.is_none()
                    && !held
                    && lost.is_none()
                    && !matches!(task_outcome.as_str(), "completed" | "rested")
                    && let Err(e) = hand_off::wake_lost(arc, id, finished_ms)
                {
                    report.errors.push(e);
                }
                let settled = match again {
                    Some(at_ms) => arc
                        .retry_scheduled_task(id, claim, at_ms)
                        .map_or_else(|e| Err(e.into()), |_| Ok(())),
                    None if unanswered => {
                        let stopped = outcome_str == "cancelled";
                        (self.daemon).unanswered_told(arc, &key, id, claim, stopped)
                    }
                    None => match tell() {
                        Ok(()) => arc
                            .complete_scheduled_task(id, claim, &task_outcome)
                            .map_or_else(|e| Err(e.into()), |_| Ok(())),
                        // Still due, so the next pass tells of it.
                        Err(e) => {
                            report.errors.push(e.to_string());
                            arc.release_scheduled_task_claim(&claimed)
                                .map_or_else(|e| Err(e.into()), |_| Ok(()))
                        }
                    },
                };
                retry_at_ms = again;
                if let Err(e) = settled {
                    report.errors.push(e.to_string());
                }
            }
        }
        let open = held_ended.is_none() && waiting_on.is_none() && retry_at_ms.is_none();
        if open && claimed.task.id.starts_with(MOVED_ON) {
            let why = format!("{outcome_str}: {summary}");
            let said = held::report_open(root, &claimed.task.id, &run_session, &why, finished_ms);
            report.errors.extend(said.err());
        }
        self.daemon.mark_snapshots_dirty();
        let delivered_to_target = verdict.as_ref().filter(|_| !handed).map(|v| {
            matches!(v, ReminderVerdict::Delivered)
                && sends_to_target.iter().any(|d| !d.relay_queued())
        });
        let submission = sends_to_target
            .iter()
            .filter_map(|d| d.submission)
            .max_by_key(|s| *s == ouro_sense_sdk::A2aSubmission::Receiver)
            .map(|s| s.as_str());
        let mut ran =
            TelemetryEvent::new("scheduler", "scheduled_task_ran", Level::Info, finished_ms)
                .attr("task_id", claimed.task.id.as_str())
                .attr("one_shot", claimed.task.one_shot)
                .attr("outcome", outcome_str.as_str())
                .attr("steps", steps);
        if let Some(delivered) = delivered_to_target {
            ran = ran.attr("delivered", delivered).attr("attempt", attempt);
        }
        let mut event = json!({
            "task_id": claimed.task.id,
            "title": claimed.task.title,
            "outcome": outcome_str,
            "steps": steps,
            "one_shot": claimed.task.one_shot,
            "delivered": delivered_to_target,
            "attempt": target.as_ref().map(|_| attempt),
            "retry_at_ms": retry_at_ms,
            "diagnostic": diagnostic,
        });
        if let Some(submission) = submission {
            ran = ran.attr("submission", submission);
            event["submission"] = json!(submission);
        }
        self.emit(ran);
        self.publish_event("scheduler_task_ran", event, finished_ms);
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
        let mut may_wait = false;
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
            // A habit's first run doesn't wait.
            if due.last_ms.is_some() {
                may_wait = true;
                if let Some(since) = self.holds(HABITS, now_ms) {
                    held_back().insert(rec.id.clone(), since);
                    continue;
                }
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

            let mut req = build_habit_prompt(arc, &rec, &due, now_ms, trust);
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
        if !may_wait {
            self.holds_nothing(HABITS);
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
            || self.daemon.leaving.is_cancelled()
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
            let desk = (self.daemon.desk_home()).filter(|_| self.daemon.bundle().agent.desk);
            match crate::proprioception::inner::fix::dispatch(
                &self.daemon,
                arc,
                self.lanes.executor(LaneName::Inner),
                || admit_habit_run(remaining),
                &|issue| crate::hands::friction_issue::check(desk.as_deref(), issue),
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

    fn poll_pause_issues(&self, report: &mut TickReport) -> bool {
        let now = self.daemon.clock().now_ms();
        let last = self.checked_pauses_ms.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < PAUSE_GITHUB_INTERVAL_MS {
            return false;
        }
        self.daemon.refresh_bundle();
        let Some(arc) = self.ready(now, report) else {
            return false;
        };
        self.checked_pauses_ms.store(now.max(1), Ordering::Relaxed);
        self.check_pauses(&arc, now, true, report)
    }

    fn check_pauses(
        &self,
        arc: &ArcStore,
        now: u64,
        github: bool,
        report: &mut TickReport,
    ) -> bool {
        let mut errors = Vec::new();
        let lookup: &(dyn Fn(&str) -> notes::Ended + Sync) =
            &|name| notes::ended(name, self.github);
        let made = habit_pause::check(arc, now, github.then_some(lookup), &mut errors)
            .unwrap_or_else(|e| {
                errors.push(e.to_string());
                false
            });
        if made {
            self.daemon.mark_snapshots_dirty();
        }
        for e in errors {
            let error = self.daemon.redactor().redact(&e);
            self.emit(
                TelemetryEvent::new("scheduler", "habit_pause_check_failed", Level::Warn, now)
                    .attr("error", error.as_str()),
            );
            report.errors.push(error);
        }
        made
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
        let mut ended = None;
        let (outcome_str, steps, summary, paid_turn) = match self
            .daemon
            .try_run_scheduled_turn_arc(req, self.lanes.executor(req.lane))
        {
            Ok(Some(r)) => {
                finished = r.status != "in_progress";
                if stopped_early(&r.status) {
                    ended = Some(json!({
                        "status": r.status,
                        "text": self.daemon.redactor().redact(&r.text),
                    }));
                }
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
        if let Err(e) = arc.record_habit_run(key, &receipt, finished, ended.as_ref()) {
            report.errors.push(e.to_string());
        }
        if outcome_str == "refused"
            && let Err(e) = self.tell_blocked_habit(arc, rec, req.trust, finished_ms)
        {
            report.errors.push(e.to_string());
        }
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

    /// Wakes the agent when a model refused habit `rec` twice in a row. The first time, its next run
    /// reads what became of this one, and decides.
    fn tell_blocked_habit(
        &self,
        arc: &ArcStore,
        rec: &Record,
        trust: Trust,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        let Some(row) = arc.refused_in_a_row(&rec.id)?.filter(|row| row.0 > 1) else {
            return Ok(());
        };
        let blocked = Blocked {
            what: ("habit", &rec.id),
            trust,
            created_by_session: None,
            next_ms: arc.habit_due(rec, now_ms).next_ms,
            row,
        };
        tell_blocked(&self.daemon, arc, blocked)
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
        crate::hands::friction_issue::spawn(Arc::clone(&self.daemon), Arc::clone(&stop_pair));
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
                // Each loop comes back here when its round is done.
                let wait = |time: Duration, woken: &AtomicBool| {
                    self.daemon.progress.moved();
                    let stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (stopped, _) = cvar
                        .wait_timeout_while(stopped, time, |stopped| {
                            !*stopped && !woken.swap(false, Ordering::SeqCst)
                        })
                        .unwrap_or_else(PoisonError::into_inner);
                    !*stopped
                };
                let (kicked, never) = (AtomicBool::new(run_on_start), AtomicBool::new(false));
                let wake_tasks = || {
                    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    kicked.store(true, Ordering::SeqCst);
                    cvar.notify_all();
                };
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
                                wake_tasks();
                            }
                        }
                    });
                    // Neither a long habit nor a slow GitHub check should hold up other wakes.
                    threads.spawn(|| {
                        let start = AtomicBool::new(run_on_start);
                        while wait(interval, &start) {
                            if self.poll_pause_issues(&mut TickReport::default()) {
                                wake_tasks();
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
                    // Reading a day back asks the model for minutes, so it has a thread too.
                    threads.spawn(|| {
                        while wait(interval, &never) {
                            self.daemon.read_a_day_back(&self.lanes, &self.daily);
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
                    this.went_on();
                    while wait(interval, &kicked) {
                        this.tick_tasks(Some(&start));
                    }
                });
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
    /// Has the scheduler start nothing more, without waiting for the turns it started.
    pub fn ask_to_stop(&self) {
        let (lock, cvar) = &*self.stop_pair;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cvar.notify_all();
    }

    /// Signals the background scheduler thread to stop immediately and joins it.
    pub fn stop(&self) {
        self.ask_to_stop();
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
    /// As [`crate::SharedState`]'s.
    pub(crate) picker: Arc<crate::hands::memory_reader::MemoryReader>,
    /// The daemon's own, so a habit runs on the bundle as it is now.
    pub(crate) versions: Arc<crate::BundleVersion>,
    pub(crate) instructions: Arc<str>,
    pub(crate) store: Arc<ArcStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) redactor: Arc<SecretRedactor>,
    pub(crate) sink: Arc<crate::nerves::surface_usage::LedgerSink>,
    /// Whether stderr is a log.
    pub(crate) logs: Arc<AtomicBool>,
    pub(crate) policy: PolicyEngine,
    pub(crate) session_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub(crate) lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    pub(crate) base_tools: Weak<dyn ToolExecutor>,
    pub(crate) exporter: Weak<DebouncedSnapshotExporter>,
    pub(crate) steering: Arc<crate::proprioception::steering::Steering>,
    pub(crate) copies: crate::hands::tools::CopiesSlot,
    /// `None` when the daemon runs on tools of its caller's.
    pub(crate) files: Option<ouro_hands::Place>,
    pub(crate) sense_host: Arc<Mutex<Option<ouro_sense_host::host::Host>>>,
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
        let _turn = Turn::enter(Some(Turn::new(&session, self.clock.now_ms())));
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
                None,
            )),
            tools,
        ]));
        let tools = version.discovery(tools);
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
        let due = self.store.habit_due(&rec, now_ms);
        let mut req = build_habit_prompt(&self.store, &rec, &due, now_ms, trust);
        let prompt = std::mem::take(&mut req.message);

        let mut cfg = TurnConfig::new(&bundle.agent.name, &session, lane.as_str(), &model_name);
        cfg.trust = trust;
        cfg.rest_enabled = true;
        cfg.max_tokens = lane_cfg.max_tokens;
        cfg.effort = lane_cfg.effort;
        cfg.thinking = lane_cfg.thinking.clone();
        cfg.never_stand_in.clone_from(&bundle.agent.never_stand_in);

        let budget = crate::context_budget(&model_name, cfg.max_tokens, &bundle.agent.context);
        let mut evidence = format!(
            "time_utc: {}\nsense: habit\ntrust: {}",
            format_utc_iso8601(now_ms),
            format_trust(trust)
        );
        if let Some(line) = req.habit_evidence(&self.redactor) {
            crate::push_line(&mut evidence, &line);
        }
        if trust == Trust::Family
            && let Some(text) = crate::costs::jumps_untold(&self.store, &session, now_ms)
        {
            crate::push_line(&mut evidence, &self.redactor.redact(&text));
        }
        let view = crate::proprioception::now_board::View {
            arc: &self.store,
            copies: self.copies.get().map(Arc::as_ref),
            bundle_root: bundle.root(),
            steering: &self.steering,
            session: &session,
            friend_id: None,
            whole: trust == Trust::Family,
            shown: crate::proprioception::shown::Shown::to(
                &self.store,
                bundle.root(),
                &session,
                None,
                None,
                now_ms,
            ),
            hours: bundle.agent.context.now_board_hours,
            no_calls: crate::proprioception::now_board::no_calls(&self.sense_host),
        };
        let limits = crate::proprioception::limits::told(&view, "", now_ms, &self.redactor);
        crate::push_line(&mut evidence, &limits.unwrap_or_default());
        for text in crate::proprioception::inner::shared_now(
            &view,
            (lane == LaneName::Inner && !trust.is_guest()).then_some(model.as_ref()),
            now_ms,
            &self.redactor,
        ) {
            crate::push_line(&mut evidence, &text);
        }
        let origin = req.habit_origin.as_ref();
        let audience = (!trust.is_guest())
            .then(|| Audience::of_habit(&self.store, bundle.root(), view.whole, habit_id, origin))
            .flatten();
        let applies = audience.map(|audience| {
            Arc::new(Applies::new(
                bundle.root().to_path_buf(),
                audience,
                &session,
                Arc::clone(&self.redactor),
                Arc::clone(&self.clock),
                Arc::clone(&self.sink) as _,
            ))
        });
        cfg.remind = applies.clone().map(|a| a as Arc<dyn Remind>);
        let offered_names: Vec<String> = (crate::offered_tools(tools.as_ref(), trust).iter())
            .map(|tool| tool.name.clone())
            .collect();
        let instructions = crate::instructions_for(&self.instructions, trust);
        let instructions = crate::with_skills(&instructions, &version.extensions.skills);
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
        let log = crate::log_sink(&self.sink, &self.logs, &self.redactor);
        let turn_sink = crate::TurnSink {
            sink: Arc::clone(&self.sink),
            log: Arc::clone(&log),
        };
        let model = SessionMediaExecutor::new(
            model.as_ref(),
            bundle.root(),
            log.as_ref(),
            self.clock.as_ref(),
        );
        // A habit's history is read at the trust it runs with now.
        let mut looped = crate::TrimmingExecutor::new(
            &model,
            budget,
            &session,
            log.as_ref(),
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
        looped.ledger = Some(crate::costs::ledger(
            &self.store,
            &self.clock,
            Arc::clone(&self.sink) as _,
            &session,
        ));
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
            telemetry: &turn_sink,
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
            None,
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
        let handed_off = InTurn::begin(
            &self.store,
            &self.redactor,
            &session,
            &cancel,
            trust,
            None,
            false,
        );
        let own_jobs = OwnJobs::of_turn(
            &self.store,
            &self.redactor,
            &session,
            &cancel,
            self.clock.now_ms(),
        );
        let prompt = Message::user_text(prompt);
        let said = applies.as_ref().and_then(|applies| {
            applies.opening(
                &self.picker,
                &prompt,
                &history,
                &offered_names,
                &version.extensions.skills,
                &cancel,
            )
        });
        crate::push_line(&mut evidence, &said.unwrap_or_default());
        let about_tools = (applies.as_ref()).and_then(|a| a.about_tools(&history, &offered_names));
        crate::push_line(&mut evidence, &about_tools.unwrap_or_default());
        let mut opening = ouro_mind::prompt::attach_turn_context(&prompt, &evidence);
        opening.turn_clock = Some(ouro_core::TurnClock {
            shown_ms: now_ms,
            friend_id: None,
            approval_id: None,
        });
        let mut first = true;
        let mut cost = crate::costs::OwnCost::of_turn(
            &self.store,
            self.clock.as_ref(),
            &session,
            !trust.is_guest(),
        );
        let mut news = |history: &[Message], step: &mut ouro_core::turn::NewsStep| {
            let news = view.news(self.clock.now_ms());
            let mut news = Vec::from_iter(news.map(|text| self.redactor.redact(&text)));
            let jobs = handed_off.news(history);
            if !std::mem::take(&mut first) {
                news.extend(crate::local_time::news_clock(
                    bundle.root(),
                    &self.redactor,
                    self.clock.as_ref(),
                    step,
                    !news.is_empty() || !jobs.is_empty(),
                ));
            }
            news.extend(applies.as_ref().and_then(|applies| {
                applies.after_step(&self.picker, history, &offered_names, &cancel)
            }));
            news.extend(own_jobs.news(history));
            news.extend(cost.news());
            news.extend(jobs);
            Ok(news)
        };
        let observer = TurnObserver {
            on_step_complete: Some(&mut checkpoint),
            news: Some(&mut news),
            ..TurnObserver::default()
        };
        let outcome = run_turn_observed(&deps, &cfg, &mut history, opening, observer);
        own_jobs.end(&history);
        handed_off.end(
            &history,
            outcome.as_ref(),
            (&cfg.model, deps.cancel),
            self.clock.now_ms(),
        );
        let outcome = outcome.map_err(|e| e.to_string())?;
        let new_gen = persist_session_history_cas(
            &self.store,
            bundle.root(),
            &hist_path,
            &to_save(&history),
            &session,
            history_gen.get(),
            None,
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
#[allow(clippy::unwrap_used)]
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
            "---\ncadence: 30m\nstatus: cancelled\n---\nBeat.\n",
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
                cut_off_sessions: Vec::new(),
                run_in: None,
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
    fn a_returned_message_retries_after_a_busy_history_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy-return.ouro");
        bundle(&root, false);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let store = daemon.arc_store().unwrap();
        let id = format!("{MOVED_ON}ab12");
        let mut task = task_due(&id, clock.now_ms(), "once", None);
        task.run_in = Some("cli".into());
        store.create_scheduled_task(&task).unwrap();
        store
            .record_held(
                "ab12",
                ouro_sense_host::relay::HELD_BACK,
                &json!({"sense": "imessage", "conversation_id": "chat-sam",
                    "from": "cli", "text": "Which train?"}),
                clock.now_ms(),
            )
            .unwrap();
        let model = Arc::new(CountingModel(AtomicUsize::new(0)));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            model.clone() as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );

        crate::TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.set(true));
        let first = scheduler.tick();
        assert!(first.tasks_ran.is_empty(), "{first:?}");
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
        assert!(store.latest_habit_receipt(&id).unwrap().is_none());
        assert!(
            store
                .held("ab12", ouro_sense_host::relay::HELD_END)
                .unwrap()
                .is_none()
        );

        let second = scheduler.tick();
        assert!(second.errors.is_empty(), "{second:?}");
        assert_eq!(second.tasks_ran, [id]);
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let ended = store
            .held("ab12", ouro_sense_host::relay::HELD_END)
            .unwrap()
            .unwrap();
        assert_eq!(ended["outcome"], "dropped");
        assert_eq!(ended["by"], "cli");
        let reports = root.join("desk/_friction");
        if reports.exists() {
            for report in fs::read_dir(reports).unwrap() {
                let report = fs::read_to_string(report.unwrap().path()).unwrap();
                assert!(!report.contains("no turn could judge it"), "{report}");
            }
        }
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
                cut_off_sessions: Vec::new(),
                run_in: None,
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
                cut_off_sessions: Vec::new(),
                run_in: None,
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
            crate::patience::until("the saved turn reports its busy completion", || {
                observe_daemon
                    .telemetry()
                    .iter()
                    .any(|e| e.component == "daemon" && e.name == "turn_completion_busy")
            });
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

        let error = daemon
            .save_history_cas("busy-save", &[], 0, None)
            .unwrap_err();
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
                cut_off_sessions: Vec::new(),
                run_in: None,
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
            crate::patience::until("the turn reports the busy store", || {
                count_events(&daemon, event) != 0
            });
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
            cut_off_sessions: Vec::new(),
            run_in: None,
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
    fn a_restarted_job_gets_a_fresh_quiet_period_before_monitoring() {
        for retrying in [false, true] {
            for (monitor_first, paused_ms) in [
                (false, 0),
                (true, 0),
                (false, 60 * 60_000),
                (true, 60 * 60_000),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                bundle(root, false);
                let start_ms = 1_800_000;
                let clock = Arc::new(ManualClock::new(start_ms));
                let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
                let arc = daemon.arc_store().unwrap();
                let mut task = arc.wake_task(
                    "job".into(),
                    "Job".into(),
                    "Work".into(),
                    "family",
                    start_ms,
                );
                task.status = "running".into();
                task.claim_token = Some("before-restart".into());
                task.claimed_at_ms = Some(start_ms);
                arc.create_scheduled_task(&task).unwrap();
                arc.put_record(
                    ouro_arc::KIND_HAND_OFFS,
                    "job",
                    &json!({
                        "asker": "chat", "job": "Work", "done_when": "Done",
                        "began_ms": start_ms, "moved_ms": start_ms,
                        "stuck": retrying.then_some("the previous attempt failed")
                    }),
                )
                .unwrap();

                let before_restart = crate::heart::monitors::scan(&daemon, clock.now_ms());
                assert!(before_restart.fired.is_empty(), "{before_restart:?}");
                assert!(before_restart.errors.is_empty(), "{before_restart:?}");
                drop(arc);
                drop(daemon);
                clock.advance(60 * 60_000);
                let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
                let arc = daemon.arc_store().unwrap();
                let scheduler = BackgroundScheduler::new(
                    daemon.clone(),
                    Arc::new(SyntheticModel),
                    SchedulerConfig::default(),
                );
                daemon.set_paused(true).unwrap();
                let paused = scheduler.tick_tasks(None);
                assert!(paused.skipped_paused);
                assert!(paused.monitors_fired.is_empty(), "{paused:?}");
                clock.advance(paused_ms);
                daemon.set_paused(false).unwrap();
                let restarted_at = clock.now_ms();
                if monitor_first {
                    let first = crate::heart::monitors::scan(&daemon, clock.now_ms());
                    assert!(first.fired.is_empty(), "{first:?}");
                    assert!(first.errors.is_empty(), "{first:?}");
                }
                let start = |_: &ArcStore, _: &ClaimedScheduledTask, _: u64| Ok(());
                let first = scheduler.tick_tasks(Some(&start));
                assert!(first.monitors_fired.is_empty(), "{first:?}");
                assert!(first.errors.is_empty(), "{first:?}");
                let claimed = arc.get_scheduled_task("job").unwrap().unwrap().body;
                assert_eq!(claimed.status, "running");
                assert_eq!(claimed.claimed_at_ms, Some(restarted_at));

                clock.advance(15 * 60_000 - 1);
                let before = crate::heart::monitors::scan(&daemon, clock.now_ms());
                assert!(before.fired.is_empty(), "{before:?}");
                assert!(before.errors.is_empty(), "{before:?}");
                clock.advance(1);
                let quiet = crate::heart::monitors::scan(&daemon, clock.now_ms());
                assert_eq!(quiet.fired, ["wake-job-1"]);
                assert!(quiet.errors.is_empty(), "{quiet:?}");
                let notice = arc.get_scheduled_task("wake-job-1").unwrap().unwrap().body;
                assert!(notice.prompt.contains("no step finished for 15 minutes"));
                let again = crate::heart::monitors::scan(&daemon, clock.now_ms());
                assert!(again.fired.is_empty(), "{again:?}");
                assert!(again.errors.is_empty(), "{again:?}");
            }
        }
    }

    #[test]
    fn a_job_claimed_later_in_a_pass_gets_its_own_quiet_period() {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), false);
        let clock = Arc::new(ManualClock::new(1_800_000));
        let daemon = Arc::new(Daemon::open(dir.path()).unwrap().with_clock(clock.clone()));
        let arc = daemon.arc_store().unwrap();
        for id in ["earlier", "job"] {
            arc.create_scheduled_task(&arc.wake_task(
                id.into(),
                id.into(),
                "Work".into(),
                "family",
                clock.now_ms(),
            ))
            .unwrap();
        }
        arc.create_scheduled_task(&arc.wake_task(
            "future".into(),
            "Future".into(),
            "Work".into(),
            "family",
            clock.now_ms() + 1,
        ))
        .unwrap();
        arc.put_record(
            ouro_arc::KIND_HAND_OFFS,
            "job",
            &json!({"asker":"chat","job":"Work","done_when":"Done"}),
        )
        .unwrap();
        let scheduler = BackgroundScheduler::new(
            daemon.clone(),
            Arc::new(SyntheticModel),
            SchedulerConfig::default(),
        );
        let started = RefCell::new(Vec::new());
        let start = |_: &ArcStore, task: &ClaimedScheduledTask, at: u64| {
            started.borrow_mut().push((task.task.id.clone(), at));
            if task.task.id == "earlier" {
                clock.advance(20 * 60_000);
            }
            Ok(())
        };
        let report = scheduler.tick_tasks(Some(&start));
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(
            *started.borrow(),
            [
                ("earlier".into(), 1_800_000),
                ("job".into(), clock.now_ms())
            ]
        );
        assert_eq!(
            arc.get_scheduled_task("future")
                .unwrap()
                .unwrap()
                .body
                .status,
            "active"
        );
        let first = crate::heart::monitors::scan(&daemon, clock.now_ms());
        assert!(first.fired.is_empty(), "{first:?}");
        assert!(first.errors.is_empty(), "{first:?}");
        clock.advance(15 * 60_000);
        let quiet = crate::heart::monitors::scan(&daemon, clock.now_ms());
        assert_eq!(quiet.fired, ["wake-job-1"]);
        assert!(quiet.errors.is_empty(), "{quiet:?}");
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
            let clock = Arc::new(ManualClock::new(now));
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

    #[test]
    fn a_round_that_takes_long_shows_each_step_it_gets_through() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "keeper", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let daemon = Arc::new(
            crate::Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
        );
        for title in ["one", "two"] {
            daemon.wake_agent("", title.into(), "Look.".into()).unwrap();
        }
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(crate::SyntheticModel),
            SchedulerConfig::default(),
        );
        let ago = || daemon.progress.ticked_ms_ago(clock.now_ms());
        let seen = Mutex::new(Vec::new());
        scheduler.tick_tasks(Some(&|_, _, _| {
            seen.lock().unwrap().push(ago());
            // Six minutes for each: this round alone is past the minder's five.
            clock.advance(6 * 60_000);
            Ok(())
        }));
        assert_eq!(*seen.lock().unwrap(), [Some(0), Some(0)]);
        assert_eq!(ago(), Some(0));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pause_comparison {
    use super::*;
    use crate::heart::schedule_tools::ScheduleTools;
    use ouro_arc::parse_iso8601_utc_ms;
    use ouro_core::{ManualClock, ModelError, ModelRequest, ModelStream, ToolCall, ToolContext};
    use std::io::Write;

    fn bundle(root: &std::path::Path) {
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        let lane = json!({"provider":"synthetic","model":"synthetic-1"});
        let cfg = json!({"name":"review","autoUpdate":false,"outward":lane,"inner":lane});
        std::fs::write(root.join("agent.json"), cfg.to_string()).unwrap();
    }

    #[test]
    fn a_question_arriving_during_a_pass_waits_for_the_next_eligibility_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("review.ouro");
        bundle(&root);
        let now = parse_iso8601_utc_ms("2026-12-26T22:14:00Z").unwrap();
        let clock = Arc::new(ManualClock::new(now));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let arc = daemon.arc_store().unwrap();
        let scheduler =
            BackgroundScheduler::new(daemon, Arc::new(SyntheticModel), SchedulerConfig::default());
        let first = arc.wake_task(
            "first".into(),
            "First".into(),
            "Start.".into(),
            "family",
            now,
        );
        arc.create_scheduled_task(&first).unwrap();
        let start = |store: &ArcStore, claimed: &ClaimedScheduledTask, at| {
            assert_eq!(claimed.task.id, "first");
            let question = store.wake_task(
                "habit-pause-arrived".into(),
                "Late".into(),
                "Ask?".into(),
                "family",
                at,
            );
            store.create_scheduled_task(&question).unwrap();
            Ok(())
        };
        let report = scheduler.tick_tasks(Some(&start));
        assert!(report.errors.is_empty(), "{report:?}");
        let pending = arc
            .get_scheduled_task("habit-pause-arrived")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(pending.status, "active");
        assert!(pending.claim_token.is_none());
    }

    #[test]
    fn a_local_deadline_can_run_while_github_is_still_answering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("review.ouro");
        bundle(&root);
        for (id, until) in [
            ("timed", "2026-12-26T22:14:00Z"),
            ("other", "a/tool#1\nreview_at: 2026-12-27T10:14:00Z"),
        ] {
            std::fs::write(root.join(format!("habits/{id}.md")), format!("---\nstatus: paused\npause_reason: Hold\npause_until: {until}\n---\nStay asleep.\n")).unwrap();
        }
        let now = parse_iso8601_utc_ms("2026-12-26T22:14:00Z").unwrap();
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::new(ManualClock::new(now))),
        );
        let arc = daemon.arc_store().unwrap();
        let scheduler =
            BackgroundScheduler::new(daemon, Arc::new(SyntheticModel), SchedulerConfig::default());
        let lookup = |_: &str| {
            let started = Mutex::new(Vec::new());
            let start = |_: &ArcStore, task: &ClaimedScheduledTask, _| {
                started.lock().unwrap().push(task.task.title.clone());
                Ok(())
            };
            let report = scheduler.tick_tasks(Some(&start));
            assert!(report.errors.is_empty(), "{report:?}");
            assert_eq!(started.into_inner().unwrap(), ["Review paused habit timed"]);
            Ok(None)
        };
        let mut errors = Vec::new();
        habit_pause::check(&arc, now, Some(&lookup), &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(arc.list_scheduled_tasks().unwrap().len(), 1);
    }

    #[derive(Default)]
    struct Questions(Mutex<Vec<String>>);

    impl ModelExecutor for Questions {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            let message = req.messages.last().unwrap();
            let text = message.text();
            let evidence = ouro_mind::prompt::turn_context_of(message).unwrap_or_default();
            self.0
                .lock()
                .unwrap()
                .push(text.strip_prefix(evidence).unwrap_or(&text).to_string());
            SyntheticModel.complete(req, cancel)
        }
    }

    #[test]
    fn timed_open_and_merged_ask_once_at_the_first_trigger_permanent_stays_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("review.ouro");
        bundle(&root);
        let ids = ["timed", "open", "merged", "default", "heartbeat"];
        for id in ids {
            std::fs::write(
                root.join(format!("habits/{id}.md")),
                "---\ncadence: 1m\n---\nDo not run.\n",
            )
            .unwrap();
        }
        let start = parse_iso8601_utc_ms("2026-12-26T22:14:00Z").unwrap();
        let clock = Arc::new(ManualClock::new(start));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let arc = daemon.arc_store().unwrap();
        let tools =
            ScheduleTools::new(Arc::new(arc.clone()), clock.clone()).with_bundle_root(root.clone());
        let ctx = ToolContext {
            bundle_id: "review".into(),
            session_id: "cli".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let due = "2026-12-26T22:17:00Z";
        for (id, until) in
            ids.into_iter()
                .zip([due, "a/tool#1", "a/tool#2", "a/tool#3", "permanent"])
        {
            let mut input = json!({"id":id,"status":"paused","pause_reason":"Check the hold","pause_until":until});
            if matches!(id, "open" | "merged") {
                input["review_at"] = json!(due);
            }
            let call = ToolCall {
                id: id.into(),
                name: "tune_habit".into(),
                input,
            };
            let result = tools.execute(&call, &ctx);
            assert!(!result.is_error, "{result:?}");
            if id == "default" {
                let out: Value = serde_json::from_str(&result.content).unwrap();
                assert_eq!(out["review_at"], "2026-12-27T10:14:00Z");
            }
        }
        let model = Arc::new(Questions::default());
        let mut scheduler =
            BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
        scheduler.github = |path: &str| {
            let item = match path {
                "repos/a/tool/issues/1" => json!({"number":1,"state":"open"}),
                "repos/a/tool/issues/2" => {
                    json!({"number":2,"state":"closed","pull_request":{"merged_at":"2026-12-26T22:14:00Z"}})
                }
                "repos/a/tool/issues/3" => json!({"number":3,"state":"open"}),
                _ => return Err(format!("unexpected GitHub read: {path}")),
            };
            Ok(item.to_string())
        };
        for (elapsed, expected) in [
            (0, [0, 0, 1, 0, 0]),
            (179_999, [0, 0, 1, 0, 0]),
            (180_000, [1, 1, 1, 0, 0]),
            (43_199_999, [1, 1, 1, 0, 0]),
            (43_200_000, [1, 1, 1, 1, 0]),
            (43_500_000, [1, 1, 1, 1, 0]),
        ] {
            clock.advance(start + elapsed - clock.now_ms());
            // Simulate an update check immediately before each poll without touching launchd.
            // It must not postpone the early merge or any local review deadline.
            scheduler
                .update_job_at_ms
                .store(clock.now_ms(), Ordering::SeqCst);
            // One pass queues a question; the next delivers it without moving the clock.
            for _ in 0..2 {
                let report = scheduler.tick();
                assert!(
                    report.errors.is_empty() && report.habits_ran.is_empty(),
                    "{report:?}"
                );
            }
            let prompts = model.0.lock().unwrap();
            let counts = ids.map(|id| {
                prompts
                    .iter()
                    .filter(|p| p.contains(&format!("habit `{id}` back on?")))
                    .count()
            });
            assert_eq!(counts, expected, "{prompts:?}");
            assert_eq!(prompts.len(), counts.iter().sum::<usize>());
            assert!(prompts.iter().all(|p| p.contains("who still wants it?")));
            assert!(prompts[0].contains("a/tool#2 merged"));
            assert!(prompts.iter().all(|p| !p.contains("a/tool#1 closed")));
            for id in ids {
                let habit = arc.get_record(KIND_HABITS, id).unwrap().unwrap();
                assert_eq!(extract_habit_status(&habit.body), "paused");
                assert!(arc.latest_habit_receipt(id).unwrap().is_none());
            }
            writeln!(std::io::stdout(), "pause comparison +{elapsed}ms: {ids:?} questions={counts:?}, all paused, no habit runs").unwrap();
        }
    }
}
