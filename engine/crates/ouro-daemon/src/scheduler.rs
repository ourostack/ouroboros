//! Crash-safe background habit and scheduled-task scheduler for `ouro-daemon`.
//!
//! Runs automatically inside `ouro-daemon` (`ControlServer::start` / `ouro-v2 up`) on a
//! configurable tick interval (default 30s) with clean condvar-backed shutdown on `stop`/`Drop`,
//! and exposes a deterministic synchronous [`BackgroundScheduler::tick`] method for `ManualClock`
//! tests without sleeping.
//!
//! Enforces every safety invariant before firing a turn:
//! 1. Non-LLM `paused` control flag (`control_flags` `"paused"`) skips cleanly while paused.
//! 2. `presence.owners.habits` prevents double-running recurring habits owned by another machine
//!    while still allowing local one-shot user reminders to fire.
//! 3. `habitPaidTurnsPerDay` daily cap defers recurring habits until the next UTC day and logs a
//!    telemetry event while never silently dropping user one-shot reminders.
//! 4. Per-session lock checks avoid colliding with active interactive turns.
//!
//! Each tick first picks up edits to the bundle, as a turn does when it starts, so the scheduler
//! never runs on a stale copy when no chat turn came between. A habit paused or edited in
//! `habits/<id>.md` is synced before anything is chosen to run, and a habit whose file was
//! removed, or no longer defines a habit, is retired from `ouro.db` and logs
//! `daemon.habit_retired`. A habit saved any other way is left alone.
//!
//! Two opt-in behaviors, both off by default. `agent.json`'s `scheduler` block turns them on
//! ([`SchedulerConfig::from_bundle`], which `ControlServer` starts its scheduler with), and each
//! tick reads the block again, so an edit to it takes effect without a restart:
//! - Quiet hours ([`SchedulerConfig::quiet_hours`], `scheduler.quietHours`) hold a due task that
//!   can wait, by its [`TaskUrgency`], until they end, and log `scheduler.deferred_quiet_hours`.
//! - Idle reflection ([`SchedulerConfig::auto_reflect_idle_ms`],
//!   `scheduler.autoReflectIdleMinutes`) reflects on a conversation once it has been quiet that
//!   long, with the daemon's deterministic reflection: no model call, so no paid turn.

use crate::LaneExecutorRegistry;
use crate::control_api::EventBus;
use crate::friction::{Backlog, DRAIN_COOLDOWN_MS, DRAIN_HABIT_ID};
use crate::schedule_tools::{HabitRunOutcome, HabitRunner};
use crate::{
    Daemon, DaemonError, Result, STATIC_INSTRUCTIONS, SYNTHETIC_PROVIDER, SessionMediaExecutor,
    SyntheticModel, TurnReport, TurnRequest, append_volatile_block, format_trust,
    format_utc_iso8601, load_session_history_authoritative, persist_session_history_cas, sanitize,
};
use ouro_arc::{
    ArcStore, DebouncedSnapshotExporter, HabitInput, HabitReceipt, KIND_HABITS,
    KIND_SCHEDULED_TASKS, Record, ScheduleExpr, ScheduledTask, bundle_db_path, day_from_ms,
    extract_habit_last_run_ms, extract_habit_schedule_str, extract_habit_status,
    format_iso8601_utc, next_utc_day_start_ms,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::PolicyEngine;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, MemorySink, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnObserver, TurnOutcome, run_turn_observed};
use ouro_core::{
    CancelToken, Clock, Message, ModelExecutor, OsRng, SystemBlock, ToolExecutor, Trust, random_hex,
};
use ouro_mind::{Bundle, ContextBudget, LaneName, SchedulerSettings};
use ouro_providers::model_context_window;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RUNS_PER_TICK: usize = 8;
const MAX_SUMMARY_CHARS: usize = 1_000;
/// Runs a reminder with a delivery target gets before it is reported as undelivered.
pub const MAX_REMINDER_ATTEMPTS: u32 = 3;
/// How long an undelivered reminder waits before its second and third runs.
const REMINDER_RETRY_BACKOFF_MS: [u64; 2] = [60_000, 300_000];
/// Most conversations reflected on in one tick, so a tick stays short and shutdown prompt.
const MAX_REFLECTIONS_PER_TICK: usize = 4;
/// When idle reflection first sees a conversation's history, as the scheduler starts, how much
/// longer ago than `auto_reflect_idle_ms` it may have last changed and still be reflected on. An
/// older one counts as reflected on until it changes, so a restart doesn't reflect on every
/// conversation ever saved.
const RECENT_HISTORY_MS: u64 = 86_400_000;

/// Where a scheduled task's urgency is kept when `schedule_task` is given one: a record in
/// `ouro.db`'s generic records under the task's id, `{"task_id", "urgency"}`, exported with the
/// rest of `arc/`. It sits beside the task because the task record has no field for it, and one
/// added there would be dropped the next time the task is claimed. A task without one has the
/// urgency [`TaskUrgency::default_for`] gives it.
pub const KIND_TASK_URGENCY: &str = "scheduled_task_urgency";

/// The owner's quiet hours, read from `agent.json`'s `scheduler.quietHours` by
/// [`SchedulerConfig::from_bundle`]. Defined beside that parser, so the hours `agent.json` may set
/// and the hours a host may pass are checked by the same rules.
pub use ouro_mind::QuietHours;

/// How long a due task may wait while the owner's quiet hours last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskUrgency {
    /// Runs at its time, quiet hours or not: the default for a one-shot reminder, so an alarm
    /// the owner set always goes off.
    Now,
    /// Waits out quiet hours when they end the same local day; otherwise it runs at its time, so
    /// it still arrives that day.
    Today,
    /// Waits until quiet hours end: the default for a recurring task.
    Batch,
}

impl TaskUrgency {
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "now" => Ok(Self::Now),
            "today" => Ok(Self::Today),
            "batch" => Ok(Self::Batch),
            _ => Err(format!(
                "urgency `{}` is not `now`, `today` or `batch`",
                raw.trim()
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Today => "today",
            Self::Batch => "batch",
        }
    }

    /// The urgency of a task that `schedule_task` was given none for.
    pub fn default_for(task: &ScheduledTask) -> Self {
        if task.one_shot {
            Self::Now
        } else {
            Self::Batch
        }
    }

    /// The urgency kept for `task` under [`KIND_TASK_URGENCY`], else its default.
    pub fn of(arc: &ArcStore, task: &ScheduledTask) -> std::result::Result<Self, String> {
        let Some(record) = arc
            .get_record(KIND_TASK_URGENCY, &task.id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(Self::default_for(task));
        };
        let kept = record
            .body
            .get("urgency")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Self::parse(kept).map_err(|e| format!("scheduled task `{}`: {e}", task.id))
    }

    /// When a task of this urgency that is due at `now_ms` runs instead: the end of the quiet
    /// hours `now_ms` falls in, or `None` to run now.
    pub fn hold_until(self, quiet: &QuietHours, now_ms: u64) -> Option<u64> {
        let end_ms = quiet.end_after(now_ms)?;
        match self {
            Self::Now => None,
            Self::Today => (quiet.local_day(end_ms) == quiet.local_day(now_ms)).then_some(end_ms),
            Self::Batch => Some(end_ms),
        }
    }
}

/// Configuration for [`BackgroundScheduler`].
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Wall-clock interval between background ticks (default 30s).
    pub tick_interval: Duration,
    /// Optional explicit local machine ID override (defaults to `~/.ouro-cli/machine.json`).
    pub local_machine_id: Option<String>,
    /// Optional override for `agent.json`'s `habitPaidTurnsPerDay`.
    pub habit_paid_turns_per_day: Option<u32>,
    /// Maximum due tasks/habits run in a single tick so shutdown remains responsive.
    pub max_runs_per_tick: usize,
    /// Whether to run an initial tick immediately when the background thread starts.
    pub run_on_start: bool,
    /// The owner's quiet hours. While they last, a due scheduled task whose [`TaskUrgency`] lets
    /// it wait is held until they end. `None` (the default) holds nothing;
    /// [`SchedulerConfig::from_bundle`] reads them from `agent.json`'s `scheduler.quietHours`.
    pub quiet_hours: Option<QuietHours>,
    /// Reflect on a conversation once its history has gone this many milliseconds without a
    /// change, with [`Daemon::reflect_session`]: no model call, so no paid turn. As the scheduler
    /// starts, a conversation that went quiet more than a day before that waits for its next
    /// message. `None` (the default) leaves reflection to `POST /v1/sessions/{id}/reflect`;
    /// [`SchedulerConfig::from_bundle`] reads it from `agent.json`'s
    /// `scheduler.autoReflectIdleMinutes`.
    pub auto_reflect_idle_ms: Option<u64>,
    /// Set by [`SchedulerConfig::from_bundle`]: the scheduler then reads quiet hours and idle
    /// reflection from `agent.json` again at every tick, so an edit to its `scheduler` block
    /// takes effect without a restart, and the two fields above only say what the block set as
    /// the config was made. `None` (the default) runs on those two fields as set.
    pub live: Option<LiveSchedulerSettings>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval: DEFAULT_SCHEDULER_TICK,
            local_machine_id: None,
            habit_paid_turns_per_day: None,
            max_runs_per_tick: DEFAULT_MAX_RUNS_PER_TICK,
            run_on_start: true,
            quiet_hours: None,
            auto_reflect_idle_ms: None,
            live: None,
        }
    }
}

impl SchedulerConfig {
    /// The defaults with the owner's settings from `agent.json`'s `scheduler` block: quiet hours
    /// and idle reflection, each off unless the block sets it. A setting the block gets wrong
    /// stays off, and the bundle carries a `scheduler_settings_invalid` warning saying why.
    /// `ControlServer` starts its scheduler with these, so `ouro-v2 up` keeps them. The
    /// scheduler reads the block again at every tick ([`SchedulerConfig::live`]), so an edit to
    /// it takes effect without a restart.
    pub fn from_bundle(bundle: &Bundle) -> Self {
        let settings = bundle.agent.scheduler;
        Self {
            quiet_hours: settings.quiet_hours,
            auto_reflect_idle_ms: settings.auto_reflect_idle_ms,
            live: Some(LiveSchedulerSettings::new(settings)),
            ..Self::default()
        }
    }

    /// The quiet hours and idle reflection in force: for a config made by
    /// [`SchedulerConfig::from_bundle`], what its scheduler's latest tick read from `agent.json`;
    /// otherwise [`SchedulerConfig::quiet_hours`] and [`SchedulerConfig::auto_reflect_idle_ms`].
    pub fn settings(&self) -> SchedulerSettings {
        match &self.live {
            Some(live) => live.get(),
            None => SchedulerSettings {
                quiet_hours: self.quiet_hours,
                auto_reflect_idle_ms: self.auto_reflect_idle_ms,
            },
        }
    }

    /// The settings `GET /v1/status` and `ouro-v2 status` show as `scheduler`, as the running
    /// scheduler uses them ([`SchedulerConfig::settings`]): each is `null` while off. Quiet hours
    /// also say whether they are on at `now_ms` (`active`) and, while they are, when they end
    /// (`ends_at_ms`).
    pub fn status_json(&self, now_ms: u64) -> Value {
        settings_json(self.settings(), now_ms)
    }
}

/// [`SchedulerConfig::status_json`] for `settings`.
fn settings_json(settings: SchedulerSettings, now_ms: u64) -> Value {
    let quiet_hours = settings.quiet_hours.map(|quiet| {
        let ends_at_ms = quiet.end_after(now_ms);
        json!({
            "start_hour": quiet.start_hour(),
            "end_hour": quiet.end_hour(),
            "utc_offset_minutes": quiet.utc_offset_minutes(),
            "active": ends_at_ms.is_some(),
            "ends_at_ms": ends_at_ms,
        })
    });
    json!({
        "quiet_hours": quiet_hours,
        "auto_reflect_idle_ms": settings.auto_reflect_idle_ms,
    })
}

/// The quiet hours and idle reflection a scheduler started from `agent.json` runs on, as its
/// latest tick read them. A config's clones share them, so the copy `ControlServer` keeps for
/// `GET /v1/status` shows what the running scheduler uses, not what it started with.
#[derive(Debug, Clone, Default)]
pub struct LiveSchedulerSettings(Arc<Mutex<SchedulerSettings>>);

impl LiveSchedulerSettings {
    /// Starts with `settings`, until a tick reads others.
    pub fn new(settings: SchedulerSettings) -> Self {
        Self(Arc::new(Mutex::new(settings)))
    }

    /// The settings as the scheduler's latest tick read them.
    pub fn get(&self) -> SchedulerSettings {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `settings`, returning whether they differ from the ones kept before.
    fn replace(&self, settings: SchedulerSettings) -> bool {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = *kept != settings;
        *kept = settings;
        changed
    }
}

/// Summary of one [`BackgroundScheduler::tick`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    pub skipped_paused: bool,
    pub skipped_not_owner: bool,
    pub tasks_ran: Vec<String>,
    pub habits_ran: Vec<String>,
    pub deferred_by_cap: usize,
    pub skipped_session_busy: usize,
    pub errors: Vec<String>,
    /// Due tasks held until quiet hours end.
    pub deferred_quiet_hours: usize,
    /// Conversations reflected on because they went quiet, by canonical session id.
    pub sessions_reflected: Vec<String>,
    /// Quiet conversations left for a later tick because a turn was using them.
    pub reflections_skipped_busy: usize,
}

/// What the scheduler saw of a conversation's history file: a change in either is activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HistorySeen {
    len: u64,
    modified: Option<SystemTime>,
}

/// One conversation's history as idle reflection last saw it.
#[derive(Debug)]
struct WatchedHistory {
    seen: HistorySeen,
    /// When, on the daemon's clock, the history was first seen as it is now.
    since_ms: u64,
    /// Reflected on as it is now, or never to be (a scheduler session, or a reflection that
    /// failed and was reported once).
    settled: bool,
}

/// Whether `session` is one this scheduler runs its habits or tasks in, not a conversation.
fn is_scheduler_session(session: &str) -> bool {
    session.starts_with("habit:") || session.starts_with("scheduled:")
}

/// Moves a due task's next run to `until_ms` in one generation-checked write. Unlike
/// [`ArcStore::defer_scheduled_task`], which only defers recurring tasks, it holds one-shot
/// reminders too. Returns `false`, changing nothing, when the task is gone or no longer active.
fn hold_task_until(arc: &ArcStore, id: &str, until_ms: u64) -> ouro_arc::Result<bool> {
    arc.transaction(|tx| {
        let Some(record) = tx.get_record(KIND_SCHEDULED_TASKS, id)? else {
            return Ok(false);
        };
        let mut task: ScheduledTask = serde_json::from_value(record.body)?;
        if !task.enabled || task.status != "active" {
            return Ok(false);
        }
        task.next_run_ms = Some(task.next_run_ms.map_or(until_ms, |next| next.max(until_ms)));
        tx.cas_update(
            KIND_SCHEDULED_TASKS,
            id,
            record.generation,
            &serde_json::to_value(&task)?,
        )?;
        Ok(true)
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
fn synced_habit_file(rec: &Record) -> Option<&str> {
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
            retired.push(habit);
        }
        Ok(retired)
    })
}

/// Reads the stable local machine ID from `~/.ouro-cli/machine.json` without mutating disk.
pub fn read_local_machine_id() -> Option<String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let path = home.join(".ouro-cli").join("machine.json");
    let text = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    val.get("machineId")
        .or_else(|| val.get("machine_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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
    let mut out: String = trimmed.chars().take(MAX_SUMMARY_CHARS).collect();
    out.push('…');
    out
}

pub(crate) fn report_is_paid_turn(report: &TurnReport) -> bool {
    matches!(
        report.status.as_str(),
        "completed"
            | "completed_truncated"
            | "loop_broken"
            | "budget_exceeded"
            | "timed_out"
            | "awaiting_approval"
    )
}

fn resolve_task_trust(task: &ScheduledTask) -> Trust {
    match task.trust.as_deref() {
        Some("family") => Trust::Family,
        Some("friend") => Trust::Friend,
        _ if task.one_shot || task.target_sense.is_some() => Trust::Family,
        _ => Trust::Friend,
    }
}

/// The trust a habit's turn runs with. A bundle habit is the owner's own standing instruction, so
/// it runs as Family unless it sets `trust` (in the frontmatter of `habits/<id>.md`, or at the top
/// level of the record) to `friend`, `acquaintance` or `stranger`. When both places set it, the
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
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "family" => Trust::Family,
                "friend" => Trust::Friend,
                "acquaintance" => Trust::Acquaintance,
                "stranger" => Trust::Stranger,
                _ => {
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

pub(crate) fn build_habit_prompt(
    habit_id: &str,
    title: &str,
    cadence: Option<&str>,
    body: &str,
    now_ms: u64,
) -> String {
    let cadence_line = cadence
        .map(|c| format!("Cadence: {c}\n"))
        .unwrap_or_default();
    format!(
        "[Habit: {title} (id: {habit_id})]\n\
         {cadence_line}\
         Triggered at (UTC): {}\n\n\
         {}",
        format_iso8601_utc(now_ms),
        body.trim()
    )
}

/// The conversation a one-shot reminder must reach (`target_sense` and
/// `target_conversation_id` both set). Such a reminder is done only once a `send_message`
/// receipt shows it was delivered there.
fn reminder_target(task: &ScheduledTask) -> Option<(&str, &str)> {
    if !task.one_shot {
        return None;
    }
    let sense = task.target_sense.as_deref().map(str::trim)?;
    let conversation = task.target_conversation_id.as_deref().map(str::trim)?;
    (!sense.is_empty() && !conversation.is_empty()).then_some((sense, conversation))
}

/// Which run of a reminder this is: one more than the runs its receipts record. A store that
/// can't be read counts as the last attempt, so retries stay bounded.
fn reminder_attempt(arc: &ArcStore, task_id: &str) -> std::result::Result<u32, String> {
    let earlier = arc
        .list_habit_receipts(Some(task_id))
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|r| r.kind == "scheduled_task")
        .count();
    Ok(u32::try_from(earlier).unwrap_or(u32::MAX).saturating_add(1))
}

/// How a run of a reminder with a delivery target settles.
enum ReminderVerdict {
    /// Delivered to its target.
    Delivered,
    /// Cancelled (or taken over) while it ran: an explicit skip, so it is not run again.
    Skipped(String),
    /// Not delivered; it runs again at `at_ms`.
    Retry { at_ms: u64, why: String },
    /// Not delivered, and it won't run again; the diagnostic says why and what to do.
    Undelivered { why: String, diagnostic: String },
}

fn build_scheduled_task_prompt(task: &ScheduledTask, now_ms: u64, attempt: u32) -> String {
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
                 reaches no one: deliver this reminder with the `send_message` tool. It counts as \
                 done only once that send succeeds; otherwise it runs again. To skip it, call \
                 `cancel_scheduled_task` with id `{}`. To send it later, schedule a new reminder \
                 with `schedule_task`, then cancel this one.\n{retry_line}",
                task.id
            )
        }
        (Some(sense), Some(conv)) => format!(
            "Delivery target: sense=`{sense}`, conversation_id=`{conv}` — use the `send_message` \
             tool to deliver this reminder proactively to that conversation.\n"
        ),
        _ => String::new(),
    };
    format!(
        "[Scheduled Task: {} (id: {})]\n\
         Triggered at (UTC): {}\n\
         {target_line}\n\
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
    let trust = resolve_habit_trust(&rec.body)
        .map_err(|e| DaemonError::InvalidActionInput(format!("habit `{habit_id}`: {e}")))?;

    let now_ms = daemon.clock().now_ms();
    let title = rec
        .body
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(habit_id)
        .to_string();
    let cadence = extract_habit_schedule_str(&rec.body);
    let body = rec
        .body
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let session = format!("habit:{habit_id}");
    let mut req = TurnRequest::new(
        &session,
        &build_habit_prompt(habit_id, &title, cadence.as_deref(), &body, now_ms),
    );
    req.lane = scheduler_lane(daemon);
    req.trust = trust;
    req.transport = Some("habit".into());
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

/// Deterministic scheduler driving due `scheduled_tasks` and synced `habits` in `ouro.db`.
/// Each run goes to the executor for its own lane (habits and tasks run on the inner lane when
/// it is configured).
pub struct BackgroundScheduler {
    daemon: Arc<Daemon>,
    lanes: LaneExecutorRegistry,
    config: SchedulerConfig,
    events: Option<Arc<EventBus>>,
    reconciled: AtomicBool,
    /// When the last `state/` sweep ran ([`crate::upkeep`]), in ms; 0 before the first.
    swept_at_ms: AtomicU64,
    ownership_logged: AtomicBool,
    deferred_logged: Mutex<HashMap<String, String>>,
    /// Each conversation history by file name, as idle reflection last saw it.
    watched: Mutex<HashMap<String, WatchedHistory>>,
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
            swept_at_ms: AtomicU64::new(0),
            ownership_logged: AtomicBool::new(false),
            deferred_logged: Mutex::new(HashMap::new()),
            watched: Mutex::new(HashMap::new()),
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

    fn resolve_local_machine_id(&self) -> Option<String> {
        self.config
            .local_machine_id
            .clone()
            .or_else(read_local_machine_id)
    }

    fn effective_daily_cap(&self) -> Option<u32> {
        self.config
            .habit_paid_turns_per_day
            .or(self.daemon.bundle().agent.habit_paid_turns_per_day)
    }

    #[allow(clippy::too_many_arguments)]
    fn note_cap_deferral(
        &self,
        id: &str,
        kind: &str,
        day_utc: &str,
        used_today: u32,
        daily_cap: u32,
        now_ms: u64,
        deferred_until_ms: u64,
    ) {
        let mut logged = self
            .deferred_logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let already = logged.get(id).is_some_and(|d| d == day_utc);
        if !already {
            logged.insert(id.to_string(), day_utc.to_string());
            drop(logged);
            self.emit(
                TelemetryEvent::new("scheduler", "habit_daily_cap_reached", Level::Warn, now_ms)
                    .attr("id", id)
                    .attr("kind", kind)
                    .attr("day_utc", day_utc)
                    .attr("used_today", used_today)
                    .attr("daily_cap", daily_cap)
                    .attr("deferred_until_ms", deferred_until_ms),
            );
        }
    }

    fn task_busy_session(&self, task: &ScheduledTask, run_session: &str) -> Option<String> {
        if self.daemon.is_session_busy(run_session) {
            return Some(run_session.to_string());
        }
        if let (Some(sense), Some(conv)) = (&task.target_sense, &task.target_conversation_id) {
            let target_session = format!("{sense}:{conv}");
            if target_session != run_session && self.daemon.is_session_busy(&target_session) {
                return Some(target_session);
            }
        }
        if let Some(creator) = &task.created_by_session
            && creator != run_session
            && self.daemon.is_session_busy(creator)
        {
            return Some(creator.clone());
        }
        None
    }

    /// The quiet hours and idle reflection this tick runs on. A scheduler started from
    /// `agent.json` takes them from the bundle as it is now, which the tick has just reloaded,
    /// keeps them for status and logs `scheduler.settings_reloaded` when they changed.
    fn settings_now(&self, now_ms: u64) -> SchedulerSettings {
        let Some(live) = &self.config.live else {
            return self.config.settings();
        };
        let settings = self.daemon.bundle().agent.scheduler;
        if live.replace(settings) {
            let shown = settings_json(settings, now_ms);
            self.emit(
                TelemetryEvent::new("scheduler", "settings_reloaded", Level::Info, now_ms)
                    .attr("quiet_hours", shown["quiet_hours"].clone())
                    .attr(
                        "auto_reflect_idle_ms",
                        shown["auto_reflect_idle_ms"].clone(),
                    ),
            );
        }
        settings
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

    /// Holds each due task whose urgency lets it wait until the quiet hours `now_ms` falls in
    /// end, logging `scheduler.deferred_quiet_hours`. A recurring task is held only on the
    /// machine that owns habits, the only one that runs it.
    fn hold_for_quiet_hours(
        &self,
        arc: &ArcStore,
        quiet: Option<QuietHours>,
        now_ms: u64,
        owns_recurring: bool,
        report: &mut TickReport,
    ) {
        let Some(quiet) = quiet else {
            return;
        };
        if quiet.end_after(now_ms).is_none() {
            return;
        }
        let tasks = match arc.list_scheduled_tasks() {
            Ok(tasks) => tasks,
            Err(e) => {
                report.errors.push(e.to_string());
                return;
            }
        };
        for task in tasks {
            let due = task.enabled
                && task.status == "active"
                && task.next_run_ms.is_some_and(|next| next <= now_ms);
            if !due || (!task.one_shot && !owns_recurring) {
                continue;
            }
            // An urgency that can't be read holds nothing: the task runs at its time, as before.
            let urgency = match TaskUrgency::of(arc, &task) {
                Ok(urgency) => urgency,
                Err(e) => {
                    report.errors.push(e);
                    continue;
                }
            };
            let Some(until_ms) = urgency.hold_until(&quiet, now_ms) else {
                continue;
            };
            match hold_task_until(arc, &task.id, until_ms) {
                Ok(true) => {
                    report.deferred_quiet_hours += 1;
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "deferred_quiet_hours",
                            Level::Info,
                            now_ms,
                        )
                        .attr("task_id", task.id.as_str())
                        .attr("urgency", urgency.as_str())
                        .attr("one_shot", task.one_shot)
                        .attr("deferred_until_ms", until_ms),
                    );
                }
                // Claimed, cancelled or deleted since it was listed: nothing to hold.
                Ok(false) => {}
                Err(e) => report.errors.push(e.to_string()),
            }
        }
    }

    /// Reflects on each conversation whose history has gone `auto_reflect_idle_ms` without a
    /// change, once per change, with [`Daemon::reflect_session`]: deterministic, with no model
    /// call, so no paid turn. A conversation a turn is using is left for a later tick. Quiet is
    /// timed on the daemon's clock from when the scheduler first saw the history as it is. As the
    /// scheduler starts, a history that changed within [`RECENT_HISTORY_MS`] beyond the idle
    /// threshold is reflected on once more, which stores nothing twice; an older one waits for
    /// its next change.
    fn reflect_quiet_sessions(&self, auto_reflect_idle_ms: Option<u64>, report: &mut TickReport) {
        let Some(idle_ms) = auto_reflect_idle_ms else {
            return;
        };
        let now_ms = self.daemon.clock().now_ms();
        let dir = self.daemon.bundle().root().join("state").join("sessions");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let histories: HashMap<String, HistorySeen> = entries
            .flatten()
            .filter_map(|entry| {
                let file = entry.file_name();
                let name = file.to_str()?.strip_suffix(".history.json")?.to_string();
                let meta = entry.metadata().ok()?;
                let seen = HistorySeen {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                };
                Some((name, seen))
            })
            .collect();

        // How old a history may be, on the wall clock its modified time is on, to count as recent.
        let wall_now = SystemTime::now();
        let recent = Duration::from_millis(idle_ms.saturating_add(RECENT_HISTORY_MS));
        let mut quiet: Vec<(u64, String, HistorySeen)> = Vec::new();
        {
            let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
            watched.retain(|name, _| histories.contains_key(name));
            for (name, seen) in &histories {
                let fresh = |settled| WatchedHistory {
                    seen: *seen,
                    since_ms: now_ms,
                    settled,
                };
                let entry = match watched.entry(name.clone()) {
                    Entry::Occupied(slot) => {
                        let entry = slot.into_mut();
                        // It changed since the last tick: quiet starts over.
                        if entry.seen != *seen {
                            *entry = fresh(false);
                        }
                        entry
                    }
                    // Seen for the first time. One that hasn't changed lately is taken as
                    // reflected on already, until it changes.
                    Entry::Vacant(slot) => {
                        let stale = seen
                            .modified
                            .and_then(|at| wall_now.duration_since(at).ok())
                            .is_some_and(|age| age > recent);
                        slot.insert(fresh(stale))
                    }
                };
                if !entry.settled && now_ms.saturating_sub(entry.since_ms) >= idle_ms {
                    quiet.push((entry.since_ms, name.clone(), *seen));
                }
            }
        }
        quiet.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut reflected = 0usize;
        for (since_ms, name, seen) in quiet {
            if reflected >= MAX_REFLECTIONS_PER_TICK {
                break;
            }
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return;
            }
            let session = self.daemon.canonical_session(&name).into_owned();
            if is_scheduler_session(&session) {
                self.settle_history(&name, seen);
                continue;
            }
            if self.daemon.is_session_busy(&session) {
                report.reflections_skipped_busy += 1;
                self.emit(
                    TelemetryEvent::new("scheduler", "session_busy", Level::Debug, now_ms)
                        .attr("session_id", session.as_str())
                        .attr("purpose", "auto_reflect"),
                );
                continue;
            }
            reflected += 1;
            match self.daemon.reflect_session(&session) {
                Ok(r) => {
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "session_auto_reflected",
                            Level::Info,
                            now_ms,
                        )
                        .attr("session_id", session.as_str())
                        .attr("quiet_ms", now_ms.saturating_sub(since_ms))
                        .attr("episodes_saved", r.episodes_saved.len()),
                    );
                    self.publish_event(
                        "session_reflected",
                        json!({
                            "session": r.session,
                            "episodes_saved": r.episodes_saved.len(),
                            "promises": r.promises.len(),
                            "psyche_proposals": r.psyche.proposals.len(),
                            "automatic": true,
                        }),
                        now_ms,
                    );
                    report.sessions_reflected.push(session);
                }
                Err(e) => {
                    let error = self.daemon.redactor().redact(&e.to_string());
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "auto_reflect_failed",
                            Level::Warn,
                            now_ms,
                        )
                        .attr("session_id", session.as_str())
                        .attr("error", error.as_str()),
                    );
                    report.errors.push(error);
                }
            }
            self.settle_history(&name, seen);
        }
    }

    /// Marks the history saved under `name` as settled, unless it changed since it was `seen`.
    fn settle_history(&self, name: &str, seen: HistorySeen) {
        let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = watched.get_mut(name)
            && entry.seen == seen
        {
            entry.settled = true;
        }
    }

    /// Runs one deterministic scheduler pass using `daemon.clock().now_ms()`. It first picks up
    /// edits to the bundle, as a turn does when it starts, so nothing is chosen from a stale
    /// copy: a habit paused, edited or removed in `habits/` is synced into the store, and a
    /// scheduler started from `agent.json` takes its `scheduler` block as it is now. Then it runs
    /// the due scheduled tasks and habits, and reflects on conversations that went quiet when
    /// that is on.
    pub fn tick(&self) -> TickReport {
        self.daemon.refresh_bundle();
        self.sweep_state();
        let settings = self.settings_now(self.daemon.clock().now_ms());
        let mut report = self.run_due(settings.quiet_hours);
        if !report.skipped_paused {
            self.reflect_quiet_sessions(settings.auto_reflect_idle_ms, &mut report);
        }
        report
    }

    /// At most once an hour, deletes week-old shell overflow logs and cuts oversized log files
    /// in `state/` ([`crate::upkeep`]), and closes promises a week past due and deletes long
    /// closed ones ([`crate::obligations`]), so nothing the bundle leaves behind grows forever.
    fn sweep_state(&self) {
        const EVERY_MS: u64 = 60 * 60 * 1000;
        let now_ms = self.daemon.clock().now_ms();
        let last = self.swept_at_ms.load(Ordering::SeqCst);
        if last != 0 && now_ms.saturating_sub(last) < EVERY_MS {
            return;
        }
        self.swept_at_ms.store(now_ms.max(1), Ordering::SeqCst);
        let now = std::time::UNIX_EPOCH + Duration::from_millis(now_ms);
        let root = self.daemon.bundle().root();
        let swept = crate::upkeep::sweep(root, now);
        let promises = if bundle_db_path(root).exists() {
            self.daemon
                .arc_store()
                .ok()
                .map(|arc| crate::obligations::sweep(&arc, root, now_ms))
                .unwrap_or_default()
        } else {
            crate::obligations::Swept::default()
        };
        if promises != crate::obligations::Swept::default() {
            self.daemon.mark_snapshots_dirty();
        }
        if swept != crate::upkeep::Swept::default()
            || promises != crate::obligations::Swept::default()
        {
            self.emit(
                TelemetryEvent::new("scheduler", "state_swept", Level::Info, now_ms)
                    .attr("overflow_removed", swept.overflow_removed as u64)
                    .attr("logs_cut", swept.logs_cut as u64)
                    .attr("bytes_freed", swept.bytes_freed)
                    .attr("promises_lapsed", promises.lapsed.len() as u64)
                    .attr("promises_pruned", promises.pruned as u64)
                    .attr("intentions_lapsed", promises.intentions_lapsed as u64),
            );
        }
    }

    /// Runs the due scheduled tasks and habits, holding the ones that can wait while `quiet`
    /// hours last.
    fn run_due(&self, quiet: Option<QuietHours>) -> TickReport {
        let mut report = TickReport::default();
        let now_ms = self.daemon.clock().now_ms();

        // Invariant 1: non-LLM `paused` control flag suppresses all background runs cleanly.
        if self.daemon.is_paused() {
            report.skipped_paused = true;
            self.emit(TelemetryEvent::new(
                "scheduler",
                "tick_paused",
                Level::Debug,
                now_ms,
            ));
            return report;
        }

        // Avoid creating state/ouro.db on an untouched bundle that has no habits yet.
        let db_exists = bundle_db_path(self.daemon.bundle().root()).exists();
        if !db_exists && self.daemon.bundle().habits.is_empty() {
            return report;
        }

        let arc = match self.daemon.arc_store() {
            Ok(a) => a,
            Err(e) => {
                report.errors.push(e.to_string());
                return report;
            }
        };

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
        }

        // Invariant 2: `presence.owners.habits` multi-machine ownership guard.
        let habits_owner = self.daemon.bundle().agent.presence.habits_owner();
        let local_machine = self.resolve_local_machine_id();
        let owns_habits = match habits_owner {
            None => true,
            Some(owner) => local_machine.as_deref() == Some(owner),
        };
        if !owns_habits {
            report.skipped_not_owner = true;
            if !self.ownership_logged.swap(true, Ordering::SeqCst) {
                self.emit(
                    TelemetryEvent::new("scheduler", "habits_owned_elsewhere", Level::Info, now_ms)
                        .attr("owner_machine_id", habits_owner.unwrap_or_default())
                        .attr("local_machine_id", local_machine.as_deref().unwrap_or("")),
                );
            }
        }

        // Quiet hours: a due task that can wait is held until they end.
        self.hold_for_quiet_hours(&arc, quiet, now_ms, owns_habits, &mut report);

        // Invariant 3: `habitPaidTurnsPerDay` daily budget tracking.
        let daily_cap = self.effective_daily_cap();
        let day_utc = day_from_ms(now_ms);
        let mut used_today = match arc.count_paid_habit_turns_for_day(&day_utc) {
            Ok(c) => c,
            Err(e) => {
                report.errors.push(e.to_string());
                return report;
            }
        };
        let next_day_ms = next_utc_day_start_ms(now_ms);
        let max_runs = self.config.max_runs_per_tick.max(1);
        let mut runs = 0usize;

        // Phase A: Due `scheduled_tasks` (one-shot reminders always run; recurring obey cap + ownership).
        let mut skipped_task_ids: Vec<String> = Vec::new();
        while runs < max_runs {
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return report;
            }
            let cap_reached = daily_cap.is_some_and(|cap| used_today >= cap);
            if cap_reached
                && owns_habits
                && let Some(cap) = daily_cap
                && let Ok(all_tasks) = arc.list_scheduled_tasks()
            {
                for task in all_tasks {
                    if !task.one_shot
                        && task.enabled
                        && task.status == "active"
                        && task.next_run_ms.is_some_and(|t| t <= now_ms)
                    {
                        let _ = arc.defer_scheduled_task(&task.id, next_day_ms);
                        self.note_cap_deferral(
                            &task.id,
                            "scheduled_task",
                            &day_utc,
                            used_today,
                            cap,
                            now_ms,
                            next_day_ms,
                        );
                        report.deferred_by_cap += 1;
                    }
                }
            }

            let one_shot_only = !owns_habits || cap_reached;
            let claim_token = format!("sched-{now_ms}-{}", random_hex(&OsRng, 4));
            let claimed = match arc.claim_due_scheduled_task(
                now_ms,
                &claim_token,
                one_shot_only,
                &skipped_task_ids,
            ) {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    report.errors.push(e.to_string());
                    break;
                }
            };

            // Invariant 4: per-session lock check (never collide with active interactive turns).
            let run_session = format!("scheduled:{}", claimed.task.id);
            if let Some(busy_sess) = self.task_busy_session(&claimed.task, &run_session) {
                let _ = arc.release_scheduled_task_claim(&claimed);
                skipped_task_ids.push(claimed.task.id.clone());
                report.skipped_session_busy += 1;
                self.emit(
                    TelemetryEvent::new("scheduler", "session_busy", Level::Debug, now_ms)
                        .attr("task_id", claimed.task.id.as_str())
                        .attr("session_id", busy_sess),
                );
                continue;
            }

            let occurrence_ms = claimed.previous_next_run_ms.unwrap_or(now_ms);
            let target = reminder_target(&claimed.task)
                .map(|(sense, conv)| (sense.to_string(), conv.to_string()));
            let attempt = if target.is_some() {
                reminder_attempt(&arc, &claimed.task.id).unwrap_or_else(|e| {
                    report.errors.push(e);
                    MAX_REMINDER_ATTEMPTS
                })
            } else {
                1
            };
            let prompt = build_scheduled_task_prompt(&claimed.task, now_ms, attempt);
            let mut req = TurnRequest::new(&run_session, &prompt);
            req.lane = scheduler_lane(&self.daemon);
            req.trust = resolve_task_trust(&claimed.task);
            req.transport = Some("scheduler".into());
            req.inbound_key = Some(format!("scheduled:{}:{occurrence_ms}", claimed.task.id));

            let (mut outcome_str, steps, mut summary, paid_turn, delivered, waiting_on) = match self
                .daemon
                .try_run_scheduled_turn_arc(&req, self.lanes.executor(req.lane))
            {
                Ok(Some(r)) => {
                    let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                    let paid = report_is_paid_turn(&r);
                    let waiting_on = r
                        .approval
                        .as_ref()
                        .and_then(|a| a.get("tool"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    (r.status, r.steps, summary, paid, r.delivered, waiting_on)
                }
                Ok(None) => {
                    let _ = arc.release_scheduled_task_claim(&claimed);
                    skipped_task_ids.push(claimed.task.id.clone());
                    report.skipped_session_busy += 1;
                    continue;
                }
                Err(e) => {
                    let err_msg = self.daemon.redactor().redact(&e.to_string());
                    report.errors.push(err_msg.clone());
                    // A turn that failed keeps the steps it finished, a delivery among them.
                    let delivered = if target.is_some() {
                        self.daemon.saved_turn_deliveries(&run_session, &prompt)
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
            let verdict = target.as_ref().map(|(sense, conv)| {
                if delivered.iter().any(|d| d.is_to(sense, conv)) {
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
                let why = match (&waiting_on, outcome_str.as_str()) {
                    (Some(tool), _) => format!("it is waiting for approval to run `{tool}`"),
                    (None, "failed") => format!("the turn failed: {summary}"),
                    (None, "completed" | "completed_truncated") => {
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
                            format!(
                                "Reminder `{title}` ({id}) was not delivered to {sense} \
                                 conversation `{conv}`: {why}. Decide it with `ouro-v2 \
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
            let task_outcome = if matches!(verdict, Some(ReminderVerdict::Delivered)) {
                "completed".to_string()
            } else {
                outcome_str.clone()
            };
            if let Some(
                ReminderVerdict::Retry { why, .. } | ReminderVerdict::Undelivered { why, .. },
            ) = &verdict
            {
                if matches!(outcome_str.as_str(), "completed" | "completed_truncated") {
                    outcome_str = "undelivered".into();
                }
                summary = truncate_summary(&format!("Not delivered: {why}."));
            }

            let receipt = HabitReceipt::new(
                format!(
                    "rcpt-{}-{finished_ms}-{}",
                    claimed.task.id,
                    random_hex(&OsRng, 4)
                ),
                claimed.task.id.clone(),
                "scheduled_task",
                finished_ms,
                outcome_str.clone(),
                steps,
                summary,
                paid_turn,
            );
            if let Err(e) = arc.record_habit_receipt(&receipt) {
                report.errors.push(e.to_string());
            }
            let (target_sense, target_conv) = target.clone().unwrap_or_default();
            let mut retry_at_ms = None;
            let mut diagnostic = None;
            match &verdict {
                Some(ReminderVerdict::Skipped(status)) => {
                    self.emit(
                        TelemetryEvent::new(
                            "scheduler",
                            "reminder_skipped",
                            Level::Info,
                            finished_ms,
                        )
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
                    if let Err(e) = arc.complete_scheduled_task(
                        &claimed.task.id,
                        &claimed.claim_token,
                        "undelivered",
                    ) {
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
                None | Some(ReminderVerdict::Delivered) => {
                    if let Err(e) = arc.complete_scheduled_task(
                        &claimed.task.id,
                        &claimed.claim_token,
                        &task_outcome,
                    ) {
                        report.errors.push(e.to_string());
                    }
                }
            }
            self.daemon.mark_snapshots_dirty();
            if paid_turn {
                used_today = used_today.saturating_add(1);
            }
            let delivered_to_target = verdict
                .as_ref()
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
            runs += 1;
        }

        // Phase B: Synced recurring `habits` (only when this machine owns habits).
        if !owns_habits || runs >= max_runs {
            return report;
        }

        // The friction drain, a built-in habit due when the friction backlog is, not by cadence.
        if !daily_cap.is_some_and(|cap| used_today >= cap)
            && !self.daemon.is_paused()
            && let Some(paid_turn) = self.drain_friction(&arc, now_ms, &mut report)
        {
            used_today = used_today.saturating_add(u32::from(paid_turn));
            runs += 1;
        }

        let habit_records = match arc.list(KIND_HABITS) {
            Ok(list) => list,
            Err(e) => {
                report.errors.push(e.to_string());
                return report;
            }
        };

        for rec in habit_records {
            if runs >= max_runs {
                break;
            }
            if self.daemon.is_paused() {
                report.skipped_paused = true;
                return report;
            }
            if !extract_habit_status(&rec.body).eq_ignore_ascii_case("active") {
                continue;
            }
            let Some(sched_str) = extract_habit_schedule_str(&rec.body) else {
                continue;
            };
            let Ok(expr) = ScheduleExpr::parse(&sched_str) else {
                self.emit(
                    TelemetryEvent::new("scheduler", "habit_schedule_invalid", Level::Warn, now_ms)
                        .attr("habit_id", rec.id.as_str())
                        .attr("schedule", sched_str.as_str()),
                );
                continue;
            };

            let receipt_last = arc
                .latest_habit_receipt(&rec.id)
                .ok()
                .flatten()
                .map(|r| r.ran_at_ms);
            let fm_last = extract_habit_last_run_ms(&rec.body);
            let effective_last = match (receipt_last, fm_last) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let Some(due_ms) = expr.habit_next_run_ms(effective_last, now_ms) else {
                continue;
            };
            if due_ms > now_ms {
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

            if let Some(cap) = daily_cap
                && used_today >= cap
            {
                self.note_cap_deferral(
                    &rec.id,
                    "habit",
                    &day_utc,
                    used_today,
                    cap,
                    now_ms,
                    next_day_ms,
                );
                report.deferred_by_cap += 1;
                continue;
            }

            let run_session = format!("habit:{}", rec.id);
            if self.daemon.is_session_busy(&run_session) {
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
            if runs > 0 && !self.habit_unchanged_since_listed(&arc, &rec) {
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

            let title = rec
                .body
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&rec.id)
                .to_string();
            let body = rec
                .body
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let prompt = build_habit_prompt(&rec.id, &title, Some(&sched_str), &body, now_ms);
            let inbound_key = format!("habit:{}:{due_ms}", rec.id);
            if let Some(paid_turn) = self.run_habit_turn(
                &arc,
                &rec.id,
                &title,
                &prompt,
                trust,
                inbound_key,
                &mut report,
            ) {
                used_today = used_today.saturating_add(u32::from(paid_turn));
                runs += 1;
            }
        }

        report
    }

    /// Runs one habit turn in `habit:<habit_id>` and records its receipt. `None` when the
    /// session turned out busy; otherwise whether the turn was paid.
    #[allow(clippy::too_many_arguments)]
    fn run_habit_turn(
        &self,
        arc: &ArcStore,
        habit_id: &str,
        title: &str,
        prompt: &str,
        trust: Trust,
        inbound_key: String,
        report: &mut TickReport,
    ) -> Option<bool> {
        let mut req = TurnRequest::new(&format!("habit:{habit_id}"), prompt);
        req.lane = scheduler_lane(&self.daemon);
        req.trust = trust;
        req.transport = Some("habit".into());
        req.inbound_key = Some(inbound_key);

        let (outcome_str, steps, summary, paid_turn) = match self
            .daemon
            .try_run_scheduled_turn_arc(&req, self.lanes.executor(req.lane))
        {
            Ok(Some(r)) => {
                let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                let paid = report_is_paid_turn(&r);
                (r.status, r.steps, summary, paid)
            }
            Ok(None) => {
                report.skipped_session_busy += 1;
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
        if let Err(e) = arc.record_habit_receipt(&receipt) {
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
        Some(paid_turn)
    }

    /// Wakes the agent to drain its friction queue when the open records in `desk/_friction/`
    /// cross Desk's drain thresholds ([`Backlog`]), at most once per [`DRAIN_COOLDOWN_MS`], as a
    /// Family-trust habit turn in `habit:friction-drain`. `None` when it didn't run; otherwise
    /// whether the turn was paid.
    fn drain_friction(&self, arc: &ArcStore, now_ms: u64, report: &mut TickReport) -> Option<bool> {
        let backlog = Backlog::scan(self.daemon.bundle().root(), now_ms);
        if !backlog.config.autonomous_drain || !backlog.drain_due() {
            return None;
        }
        let last = arc
            .latest_habit_receipt(DRAIN_HABIT_ID)
            .ok()
            .flatten()
            .map(|r| r.ran_at_ms);
        if last.is_some_and(|t| now_ms.saturating_sub(t) < DRAIN_COOLDOWN_MS) {
            return None;
        }
        self.emit(
            TelemetryEvent::new("scheduler", "friction_drain_due", Level::Info, now_ms)
                .attr("open", backlog.open.len() as u64)
                .attr("reasons", backlog.reasons.join("; ")),
        );
        self.run_habit_turn(
            arc,
            DRAIN_HABIT_ID,
            "Friction drain",
            &backlog.drain_prompt(now_ms),
            Trust::Family,
            format!("habit:{DRAIN_HABIT_ID}:{now_ms}"),
            report,
        )
    }

    /// Spawns the scheduler on a dedicated background thread (`"ouro-scheduler"`) and returns a
    /// [`SchedulerHandle`] that stops and joins the thread cleanly on [`SchedulerHandle::stop`]
    /// or [`Drop`].
    pub fn spawn(self) -> SchedulerHandle {
        let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_pair = Arc::clone(&stop_pair);
        let interval = self.config.tick_interval.max(Duration::from_millis(1));
        let run_on_start = self.config.run_on_start;
        let thread = std::thread::Builder::new()
            .name("ouro-scheduler".into())
            .spawn(move || {
                let (lock, cvar) = &*bg_pair;
                if run_on_start {
                    let stopped = *lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if stopped {
                        return;
                    }
                    let _ = self.tick();
                }
                loop {
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        return;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(guard, interval)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        return;
                    }
                    drop(guard);
                    let _ = self.tick();
                }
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
    pub(crate) bundle: Bundle,
    pub(crate) store: Arc<ArcStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) redactor: Arc<SecretRedactor>,
    pub(crate) sink: Arc<MemorySink>,
    pub(crate) policy: PolicyEngine,
    pub(crate) session_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub(crate) lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    pub(crate) base_tools: Weak<dyn ToolExecutor>,
    pub(crate) exporter: Weak<DebouncedSnapshotExporter>,
}

impl LiveHabitRunner {
    fn lock_for(&self, session: &str) -> Arc<Mutex<()>> {
        let mut map = self
            .session_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(session.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn history_path(&self, session: &str) -> PathBuf {
        self.bundle
            .root()
            .join("state")
            .join("sessions")
            .join(format!("{}.history.json", sanitize(session)))
    }
}

impl HabitRunner for LiveHabitRunner {
    fn run_habit_now(&self, habit_id: &str) -> std::result::Result<HabitRunOutcome, String> {
        let rec = self
            .store
            .get_record(KIND_HABITS, habit_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("habit `{habit_id}` not found in synced habits"))?;
        let trust =
            resolve_habit_trust(&rec.body).map_err(|e| format!("habit `{habit_id}`: {e}"))?;

        let lane = if self.bundle.agent.inner.is_complete() {
            LaneName::Inner
        } else {
            LaneName::Outward
        };
        let lane_cfg = self.bundle.agent.lane(lane);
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

        let session = format!("habit:{habit_id}");
        let lock = self.lock_for(&session);
        let Ok(_guard) = lock.try_lock() else {
            return Err(format!("habit `{habit_id}` is already running"));
        };

        let hist_path = self.history_path(&session);
        let loaded = load_session_history_authoritative(&self.store, &session, &hist_path)?;
        let mut history: Vec<Message> = loaded.messages;
        let history_gen = std::cell::Cell::new(loaded.generation);

        let hooks = match std::fs::read_to_string(self.bundle.root().join("hooks.json")) {
            Ok(text) => {
                Hooks::from_json(&text, Arc::clone(&self.redactor)).map_err(|e| e.to_string())?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Hooks::empty(),
            Err(e) => return Err(format!("cannot read hooks.json: {e}")),
        };

        let now_ms = self.clock.now_ms();
        let title = rec
            .body
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(habit_id)
            .to_string();
        let cadence = extract_habit_schedule_str(&rec.body);
        let body = rec
            .body
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prompt = build_habit_prompt(habit_id, &title, cadence.as_deref(), &body, now_ms);

        let mut cfg = TurnConfig::new(
            &self.bundle.agent.name,
            &session,
            lane.as_str(),
            &model_name,
        );
        cfg.trust = trust;
        if let Some(mt) = lane_cfg.max_tokens {
            cfg.max_tokens = mt;
        }
        cfg.effort = lane_cfg.effort;
        cfg.thinking = lane_cfg.thinking.clone();

        let model_window = model_context_window(&model_name);
        let context_window = match self.bundle.agent.context.max_tokens {
            Some(configured) => configured.min(model_window),
            None => model_window,
        };
        let budget = ContextBudget::from_settings(context_window, &self.bundle.agent.context);
        let volatile = format!(
            "time_utc: {}\nsense: habit\ntrust: {}",
            format_utc_iso8601(now_ms),
            format_trust(trust)
        );
        let mut prompt_input = ouro_mind::PromptInput::new(
            &self.bundle,
            STATIC_INSTRUCTIONS,
            tools.descriptors(),
            &history,
            budget,
        );
        prompt_input.volatile_context = Some(&volatile);
        cfg.system = ouro_mind::assemble(&prompt_input).system;
        if cfg.system.is_empty() {
            cfg.system
                .push(SystemBlock::cached(ouro_mind::prompt::stable_system_text(
                    &self.bundle,
                    STATIC_INSTRUCTIONS,
                )));
            cfg.system.push(SystemBlock::plain(volatile));
        }

        let rng = OsRng;
        let cancel = CancelToken::new();
        let model = SessionMediaExecutor::new(
            model.as_ref(),
            self.bundle.root(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        );
        let deps = TurnDeps {
            model: &model,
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
            self.bundle.root(),
            &hist_path,
            history,
            &session,
            history_gen.get(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        ) {
            Ok(new_gen) => history_gen.set(new_gen),
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "scheduler",
                        "history_checkpoint_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("session_id", session.as_str())
                    .attr("error", error),
                );
            }
        };
        let observer = TurnObserver {
            on_delta: None,
            on_step_complete: Some(&mut checkpoint),
        };
        let outcome = run_turn_observed(
            &deps,
            &cfg,
            &mut history,
            Message::user_text(prompt),
            observer,
        )
        .map_err(|e| e.to_string())?;
        let new_gen = persist_session_history_cas(
            &self.store,
            self.bundle.root(),
            &hist_path,
            &history,
            &session,
            history_gen.get(),
            self.sink.as_ref(),
            self.clock.as_ref(),
        )?;
        history_gen.set(new_gen);

        let (status, raw_text, steps, paid_turn) = match outcome {
            TurnOutcome::Completed {
                text,
                steps,
                truncated,
                ..
            } => (
                if truncated {
                    "completed_truncated"
                } else {
                    "completed"
                }
                .to_string(),
                text,
                steps,
                true,
            ),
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
