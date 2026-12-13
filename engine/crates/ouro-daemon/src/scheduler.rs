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

use crate::control_api::EventBus;
use crate::schedule_tools::{HabitRunOutcome, HabitRunner};
use crate::{
    Daemon, DaemonError, Result, STATIC_INSTRUCTIONS, SYNTHETIC_PROVIDER, SyntheticModel,
    TurnReport, TurnRequest, append_volatile_block, format_trust, format_utc_iso8601, sanitize,
};
use ouro_arc::{
    ArcStore, DebouncedSnapshotExporter, HabitReceipt, KIND_HABITS, ScheduleExpr, ScheduledTask,
    bundle_db_path, day_from_ms, extract_habit_last_run_ms, extract_habit_schedule_str,
    extract_habit_status, format_iso8601_utc, next_utc_day_start_ms,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::PolicyEngine;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, MemorySink, TelemetryEvent};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_core::{
    CancelToken, Clock, Message, ModelExecutor, OsRng, SystemBlock, ToolExecutor, Trust, random_hex,
};
use ouro_mind::{Bundle, ContextBudget, LaneName};
use ouro_providers::model_context_window;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RUNS_PER_TICK: usize = 8;
const MAX_SUMMARY_CHARS: usize = 1_000;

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
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval: DEFAULT_SCHEDULER_TICK,
            local_machine_id: None,
            habit_paid_turns_per_day: None,
            max_runs_per_tick: DEFAULT_MAX_RUNS_PER_TICK,
            run_on_start: true,
        }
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

fn build_scheduled_task_prompt(task: &ScheduledTask, now_ms: u64) -> String {
    let target_line = match (&task.target_sense, &task.target_conversation_id) {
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
/// `habit_receipts` and returning [`HabitRunOutcome`].
pub fn run_habit_now_on_daemon(
    daemon: &Daemon,
    model: Arc<dyn ModelExecutor>,
    habit_id: &str,
) -> Result<HabitRunOutcome> {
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
pub struct BackgroundScheduler {
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    config: SchedulerConfig,
    events: Option<Arc<EventBus>>,
    reconciled: AtomicBool,
    ownership_logged: AtomicBool,
    deferred_logged: Mutex<HashMap<String, String>>,
}

impl BackgroundScheduler {
    pub fn new(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        config: SchedulerConfig,
    ) -> Self {
        Self {
            daemon,
            model,
            config,
            events: None,
            reconciled: AtomicBool::new(false),
            ownership_logged: AtomicBool::new(false),
            deferred_logged: Mutex::new(HashMap::new()),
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

    /// Runs one deterministic scheduler pass using `daemon.clock().now_ms()`.
    pub fn tick(&self) -> TickReport {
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
            let mut req = TurnRequest::new(
                &run_session,
                &build_scheduled_task_prompt(&claimed.task, now_ms),
            );
            req.lane = scheduler_lane(&self.daemon);
            req.trust = resolve_task_trust(&claimed.task);
            req.transport = Some("scheduler".into());
            req.inbound_key = Some(format!("scheduled:{}:{occurrence_ms}", claimed.task.id));

            let (outcome_str, steps, summary, paid_turn) = match self
                .daemon
                .try_run_scheduled_turn_arc(&req, Arc::clone(&self.model))
            {
                Ok(Some(r)) => {
                    let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                    let paid = report_is_paid_turn(&r);
                    (r.status, r.steps, summary, paid)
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
                    ("failed".to_string(), 0, truncate_summary(&err_msg), false)
                }
            };

            let finished_ms = self.daemon.clock().now_ms();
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
            if let Err(e) =
                arc.complete_scheduled_task(&claimed.task.id, &claimed.claim_token, &outcome_str)
            {
                report.errors.push(e.to_string());
            }
            self.daemon.mark_snapshots_dirty();
            if paid_turn {
                used_today = used_today.saturating_add(1);
            }
            self.emit(
                TelemetryEvent::new("scheduler", "scheduled_task_ran", Level::Info, finished_ms)
                    .attr("task_id", claimed.task.id.as_str())
                    .attr("one_shot", claimed.task.one_shot)
                    .attr("outcome", outcome_str.as_str())
                    .attr("steps", steps),
            );
            self.publish_event(
                "scheduler_task_ran",
                json!({
                    "task_id": claimed.task.id,
                    "title": claimed.task.title,
                    "outcome": outcome_str,
                    "steps": steps,
                    "one_shot": claimed.task.one_shot,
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
            let mut req = TurnRequest::new(
                &run_session,
                &build_habit_prompt(&rec.id, &title, Some(&sched_str), &body, now_ms),
            );
            req.lane = scheduler_lane(&self.daemon);
            req.trust = trust;
            req.transport = Some("habit".into());
            req.inbound_key = Some(format!("habit:{}:{due_ms}", rec.id));

            let (outcome_str, steps, summary, paid_turn) = match self
                .daemon
                .try_run_scheduled_turn_arc(&req, Arc::clone(&self.model))
            {
                Ok(Some(r)) => {
                    let summary = truncate_summary(&self.daemon.redactor().redact(&r.text));
                    let paid = report_is_paid_turn(&r);
                    (r.status, r.steps, summary, paid)
                }
                Ok(None) => {
                    report.skipped_session_busy += 1;
                    continue;
                }
                Err(e) => {
                    let err_msg = self.daemon.redactor().redact(&e.to_string());
                    report.errors.push(err_msg.clone());
                    ("failed".to_string(), 0, truncate_summary(&err_msg), false)
                }
            };

            let finished_ms = self.daemon.clock().now_ms();
            let receipt = HabitReceipt::new(
                format!("rcpt-{}-{finished_ms}-{}", rec.id, random_hex(&OsRng, 4)),
                rec.id.clone(),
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
            if paid_turn {
                used_today = used_today.saturating_add(1);
            }
            self.emit(
                TelemetryEvent::new("scheduler", "habit_ran", Level::Info, finished_ms)
                    .attr("habit_id", rec.id.as_str())
                    .attr("outcome", outcome_str.as_str())
                    .attr("steps", steps),
            );
            self.publish_event(
                "scheduler_habit_ran",
                json!({
                    "habit_id": rec.id,
                    "title": title,
                    "outcome": outcome_str,
                    "steps": steps,
                }),
                finished_ms,
            );
            report.habits_ran.push(rec.id);
            runs += 1;
        }

        report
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
    pub(crate) model_slot: Arc<Mutex<Option<Arc<dyn ModelExecutor>>>>,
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
            .model_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        let mut history: Vec<Message> = std::fs::read_to_string(&hist_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();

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
        let budget = ContextBudget::from_settings(
            context_window,
            cfg.max_tokens,
            &self.bundle.agent.context,
        );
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
        let deps = TurnDeps {
            model: model.as_ref(),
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
        let outcome = run_turn(&deps, &cfg, &mut history, Message::user_text(prompt))
            .map_err(|e| e.to_string())?;

        if let Some(dir) = hist_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string(&history) {
            let tmp = hist_path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &hist_path);
            }
        }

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
