//! Agent tools for scheduling durable one-shot reminders and recurring autonomous tasks,
//! inspecting synced habits and daily budgets, cancelling scheduled tasks, and manually
//! triggering a synced habit (`schedule_task`, `list_scheduled_tasks`, `cancel_scheduled_task`,
//! `run_habit_now`).

use crate::heart::scheduler::{KIND_TASK_URGENCY, TaskUrgency, resolve_habit_trust};
use ouro_arc::{
    ArcStore, CronExpr, HabitReceipt, KIND_HABITS, KIND_SCHEDULED_TASKS, ScheduleExpr,
    ScheduledTask, day_from_ms, extract_habit_status, format_iso8601_utc, parse_interval_ms,
    parse_iso8601_utc_ms, sync_bundle_habits_dir,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Clock, Effect, OsRng, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
    random_hex,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

const MAX_MINUTES_SCHEDULE: u64 = 525_600 * 10; // 10 years
const MS_PER_MINUTE: u64 = 60_000;

/// Outcome returned by [`HabitRunner::run_habit_now`] and surfaced by the `run_habit_now` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HabitRunOutcome {
    pub habit_id: String,
    pub status: String,
    pub steps: u32,
    pub summary: String,
    pub receipt: HabitReceipt,
}

/// Callback interface allowing `run_habit_now` to execute a live habit turn on the owning daemon
/// without creating a strong `Arc` reference cycle.
pub trait HabitRunner: Send + Sync {
    fn run_habit_now(&self, habit_id: &str) -> std::result::Result<HabitRunOutcome, String>;
}

/// Thread-safe, `Clone` + `Default` slot holding an optional [`HabitRunner`].
#[derive(Clone, Default)]
pub struct HabitRunnerSlot(Arc<Mutex<Option<Arc<dyn HabitRunner>>>>);

impl std::fmt::Debug for HabitRunnerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let attached = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("HabitRunnerSlot")
            .field("attached", &attached)
            .finish()
    }
}

impl HabitRunnerSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, runner: Arc<dyn HabitRunner>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(runner);
    }

    pub fn get(&self) -> Option<Arc<dyn HabitRunner>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// `ToolExecutor` exposing `schedule_task`, `list_scheduled_tasks`, `cancel_scheduled_task`,
/// and `run_habit_now`.
pub struct ScheduleTools {
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    habit_paid_turns_per_day: Option<u32>,
    habits_owner: Option<String>,
    runner: HabitRunnerSlot,
    bundle_root: Option<std::path::PathBuf>,
}

fn trust_str(trust: Trust) -> String {
    crate::format_trust(trust).to_ascii_lowercase()
}

/// `input[key]` as trimmed text, `None` when missing or blank.
fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Refuses `tool` to a turn below Friend trust.
fn need_friend(tool: &str, ctx: &ToolContext) -> Result<(), String> {
    if ctx.trust < Trust::Friend {
        return Err(format!(
            "`{tool}` requires Friend or Family trust; effective trust is {:?}",
            ctx.trust
        ));
    }
    Ok(())
}

impl ScheduleTools {
    pub fn new(store: Arc<ArcStore>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            on_arc_write: None,
            habit_paid_turns_per_day: None,
            habits_owner: None,
            runner: HabitRunnerSlot::new(),
            bundle_root: None,
        }
    }

    /// The bundle whose `habits/*.md` files `tune_habit` edits.
    pub fn with_bundle_root(mut self, root: std::path::PathBuf) -> Self {
        self.bundle_root = Some(root);
        self
    }

    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_arc_write_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_arc_write = Some(hook);
        self
    }

    pub fn with_habit_paid_turns_per_day(mut self, cap: Option<u32>) -> Self {
        self.habit_paid_turns_per_day = cap;
        self
    }

    pub fn with_habits_owner(mut self, owner: Option<String>) -> Self {
        self.habits_owner = owner;
        self
    }

    pub fn with_runner_slot(mut self, slot: HabitRunnerSlot) -> Self {
        self.runner = slot;
        self
    }

    pub fn with_runner(self, runner: Arc<dyn HabitRunner>) -> Self {
        self.runner.set(runner);
        self
    }

    /// `payload` as text, with secrets scrubbed.
    fn scrub(&self, payload: &Value) -> String {
        let scrubbed = self.redactor.redact_value(payload);
        self.redactor.redact(&scrubbed.to_string())
    }

    /// `schedule_task` with `on_event`: an event monitor, which reads the events log from its
    /// end now and wakes on the first event that matches.
    fn watch_events(
        &self,
        watch: ouro_hands::MonitorRequest,
        input: &Value,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        if ["run_at", "in_minutes", "every_minutes", "cron"]
            .iter()
            .any(|key| input.get(*key).is_some_and(|v| !v.is_null()))
        {
            return Err("`on_event` wakes you when an event matches; leave out the timing".into());
        }
        let offset = self
            .bundle_root
            .as_deref()
            .and_then(|root| std::fs::metadata(ouro_arc::events_log_path(root)).ok())
            .map_or(0, |m| m.len());
        let payload = watch.register_event(&self.store, ctx, self.clock.now_ms(), offset)?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        Ok(self.scrub(&payload))
    }

    fn schedule_task(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        need_friend("schedule_task", ctx)?;
        let title = text(input, "title")
            .ok_or_else(|| "`title` (non-empty string) is required".to_string())?;
        let prompt = text(input, "prompt")
            .ok_or_else(|| "`prompt` (non-empty string) is required".to_string())?;
        if let Some(watch) = ouro_hands::MonitorRequest::parse_event(input)? {
            return self.watch_events(watch, input, ctx);
        }

        let run_at = text(input, "run_at");
        let in_minutes_val = input
            .get("in_minutes")
            .or_else(|| input.get("delay_minutes"));
        let every_minutes_val = input.get("every_minutes");
        let cron_str = text(input, "cron");

        let has_in_minutes = in_minutes_val.is_some_and(|v| !v.is_null());
        let has_every_minutes = every_minutes_val.is_some_and(|v| !v.is_null());
        let selectors = usize::from(run_at.is_some())
            + usize::from(has_in_minutes)
            + usize::from(has_every_minutes)
            + usize::from(cron_str.is_some());
        if selectors == 0 {
            return Err(
                "specify exactly one schedule timing parameter: `run_at` (ISO-8601 UTC), \
                 `in_minutes`, `every_minutes`, or `cron` (5-field UTC)"
                    .into(),
            );
        }
        if selectors > 1 {
            return Err(
                "pass only one of `run_at`, `in_minutes`, `every_minutes`, or `cron`".into(),
            );
        }

        let target_sense = text(input, "target_sense").map(str::to_string);
        let target_conversation_id = text(input, "target_conversation_id").map(str::to_string);
        if target_sense.is_some() != target_conversation_id.is_some() {
            return Err(
                "`target_sense` and `target_conversation_id` must be provided together".into(),
            );
        }
        let urgency = match input.get("urgency") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) if raw.trim().is_empty() => None,
            Some(Value::String(raw)) => Some(TaskUrgency::parse(raw)?),
            Some(other) => {
                return Err(format!(
                    "`urgency` must be `now`, `today` or `batch`, not {other}"
                ));
            }
        };

        let now_ms = self.clock.now_ms();
        let zone = match input
            .get("time_zone")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            Some(name) if !name.is_empty() => Some(crate::local_time::zone_named(
                self.bundle_root.as_deref(),
                name,
            )?),
            _ => None,
        };
        let zoned_cron = zone
            .as_ref()
            .zip(cron_str)
            .filter(|(_, c)| !c.trim_start().starts_with("CRON_TZ="))
            .map(|((tz, _), c)| format!("CRON_TZ={} {c}", tz.iana_name().unwrap_or("UTC")));
        let cron_str = zoned_cron.as_deref().or(cron_str);
        let (schedule, next_run_ms, one_shot) = if let Some(ts) = run_at {
            let run_at_ms = match &zone {
                Some((tz, _)) if parse_iso8601_utc_ms(ts).is_err() => {
                    crate::local_time::local_run_at(tz, ts, now_ms)?
                }
                _ => parse_iso8601_utc_ms(ts).map_err(|e| e.to_string())?,
            };
            if run_at_ms < now_ms {
                return Err(format!(
                    "`run_at` ({}) is in the past; current UTC time is {}",
                    format_iso8601_utc(run_at_ms),
                    format_iso8601_utc(now_ms)
                ));
            }
            (format_iso8601_utc(run_at_ms), run_at_ms, true)
        } else if let Some(v) = in_minutes_val.filter(|v| !v.is_null()) {
            let mins = v
                .as_u64()
                .filter(|m| *m >= 1 && *m <= MAX_MINUTES_SCHEDULE)
                .ok_or_else(|| {
                    format!("`in_minutes` must be an integer between 1 and {MAX_MINUTES_SCHEDULE}")
                })?;
            let run_at_ms = now_ms
                .checked_add(mins * MS_PER_MINUTE)
                .ok_or_else(|| "scheduled timestamp overflow".to_string())?;
            (format_iso8601_utc(run_at_ms), run_at_ms, true)
        } else if let Some(v) = every_minutes_val.filter(|v| !v.is_null()) {
            let mins = v
                .as_u64()
                .filter(|m| *m >= 1 && *m <= MAX_MINUTES_SCHEDULE)
                .ok_or_else(|| {
                    format!(
                        "`every_minutes` must be an integer between 1 and {MAX_MINUTES_SCHEDULE}"
                    )
                })?;
            let next_ms = now_ms
                .checked_add(mins * MS_PER_MINUTE)
                .ok_or_else(|| "scheduled timestamp overflow".to_string())?;
            (format!("{mins}m"), next_ms, false)
        } else if let Some(cron_raw) = cron_str {
            let expr = CronExpr::parse(cron_raw).map_err(|e| e.to_string())?;
            let next_ms = expr.next_after(now_ms).ok_or_else(|| {
                format!("cron expression `{cron_raw}` has no upcoming valid UTC date")
            })?;
            (cron_raw.to_string(), next_ms, false)
        } else {
            return Err("a schedule timing parameter is required".into());
        };

        let id = format!("task-{now_ms}-{}", random_hex(&OsRng, 4));
        let task = ScheduledTask {
            id: id.clone(),
            title: title.to_string(),
            prompt: prompt.to_string(),
            schedule,
            next_run_ms: Some(next_run_ms),
            last_run_ms: None,
            enabled: true,
            one_shot,
            target_sense,
            target_conversation_id,
            created_by_session: Some(ctx.session_id.clone()),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(now_ms),
            trust: Some(trust_str(ctx.trust)),
        };

        // The task and the urgency it was given are kept together or not at all.
        let task_body = serde_json::to_value(&task).map_err(|e| e.to_string())?;
        let urgency_body = urgency.map(|u| json!({"task_id": id, "urgency": u.as_str()}));
        self.store
            .transaction(|tx| {
                tx.put_record(KIND_SCHEDULED_TASKS, &id, &task_body)?;
                if let Some(body) = &urgency_body {
                    tx.put_record(KIND_TASK_URGENCY, &id, body)?;
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }

        let urgency = urgency.unwrap_or_else(|| TaskUrgency::default_for(&task));
        let payload = json!({
            "scheduled": true,
            "task": task,
            "urgency": urgency.as_str(),
            "next_run_utc": format_iso8601_utc(next_run_ms),
        });
        let mut payload = payload;
        if let Some((tz, whose)) = &zone {
            payload["next_run_local"] =
                json!(crate::local_time::local_label(tz, next_run_ms, whose));
        }
        let held = self.bundle_root.as_deref().and_then(|root| {
            crate::local_time::QuietOf::new(&self.store, root, None).held_for(
                &task,
                urgency != TaskUrgency::Now,
                now_ms,
            )
        });
        if let Some((person, _)) = held {
            payload["held_for"] = json!(format!(
                "{}: goes out when they're back (writing after 3h or more of silence), or at next_run_utc",
                person.name
            ));
        }
        Ok(self.scrub(&payload))
    }

    fn list_scheduled_tasks(&self, input: &Value) -> Result<String, String> {
        let include_completed = input
            .get("include_completed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let now_ms = self.clock.now_ms();
        let day_utc = day_from_ms(now_ms);
        let paused = self.store.flag("paused").unwrap_or(false);
        let used_today = self
            .store
            .count_paid_habit_turns_for_day(&day_utc)
            .map_err(|e| e.to_string())?;
        let remaining_today = self
            .habit_paid_turns_per_day
            .map(|cap| cap.saturating_sub(used_today));

        let all_tasks = self
            .store
            .list_scheduled_tasks()
            .map_err(|e| e.to_string())?;
        let mut scheduled_tasks = Vec::new();
        for mut task in all_tasks {
            let monitor = crate::heart::monitors::of(&self.store, &task.id);
            // Reconciliation describes the interrupted one-shot wake. Only the list describes
            // the monitor still watching for later matches; never write this back to its task.
            if task.status == "interrupted"
                && monitor.as_ref().is_some_and(|m| {
                    m.wake_on == ouro_arc::WakeOn::Event
                        && !m.done
                        && m.ended.is_none()
                        && m.expires_at_ms > now_ms
                        && m.wakes < m.max_wakes
                        && m.wake.as_ref().is_some_and(|wake| !wake.last)
                })
            {
                task.status = ouro_arc::TASK_WATCHING.into();
                task.enabled = true;
            }
            let is_active =
                task.enabled && matches!(task.status.as_str(), "active" | "running" | "watching");
            if !include_completed && !is_active {
                continue;
            }
            let last_receipt = self.store.latest_habit_receipt(&task.id).ok().flatten();
            let urgency = TaskUrgency::of(&self.store, &task)
                .ok()
                .map(TaskUrgency::as_str);
            scheduled_tasks.push(json!({
                "id": task.id,
                "title": task.title,
                "prompt": task.prompt,
                "schedule": task.schedule,
                "next_run_ms": task.next_run_ms,
                "next_run_utc": task.next_run_ms.map(format_iso8601_utc),
                "last_run_ms": task.last_run_ms,
                "last_run_utc": task.last_run_ms.map(format_iso8601_utc),
                "enabled": task.enabled,
                "one_shot": task.one_shot,
                "urgency": urgency,
                "status": task.status,
                "target_sense": task.target_sense,
                "target_conversation_id": task.target_conversation_id,
                "created_by_session": task.created_by_session,
                "last_receipt": last_receipt,
                "monitor": monitor,
            }));
        }

        let habit_records = self.store.list(KIND_HABITS).map_err(|e| e.to_string())?;
        let mut habits = Vec::new();
        for rec in habit_records {
            let title = rec
                .body
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&rec.id)
                .to_string();
            let status = extract_habit_status(&rec.body).to_string();
            let last_receipt = self.store.latest_habit_receipt(&rec.id).ok().flatten();
            let due = self.store.habit_due(&rec, now_ms);
            let (cadence, effective_last, next_run_ms) = (due.cadence, due.last_ms, due.next_ms);
            habits.push(json!({
                "id": rec.id,
                "title": title,
                "status": status,
                "cadence": cadence,
                "after_activity_minutes": due.after_activity_ms.map(|ms| ms / 60_000),
                "last_run_ms": effective_last,
                "last_run_utc": effective_last.map(format_iso8601_utc),
                "next_run_ms": next_run_ms,
                "next_run_utc": next_run_ms.map(format_iso8601_utc),
                "last_receipt": last_receipt,
            }));
        }

        let payload = json!({
            "now_ms": now_ms,
            "now_utc": format_iso8601_utc(now_ms),
            "paused": paused,
            "habits_owner": self.habits_owner,
            "budget": {
                "day_utc": day_utc,
                "used_today": used_today,
                "daily_cap": self.habit_paid_turns_per_day,
                "remaining_today": remaining_today,
                "unlimited": self.habit_paid_turns_per_day.is_none(),
            },
            "scheduled_tasks": scheduled_tasks,
            "habits": habits,
        });
        Ok(self.scrub(&payload))
    }

    fn cancel_scheduled_task(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        need_friend("cancel_scheduled_task", ctx)?;
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        let task = self
            .store
            .cancel_scheduled_task(id)
            .map_err(|e| e.to_string())?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        let payload = json!({
            "cancelled": true,
            "task": task,
        });
        Ok(self.scrub(&payload))
    }

    /// A built-in habit (one with no file of its own, such as the AX review or friends' reflect
    /// habits) is written out to `habits/<id>.md` the first time the agent tunes it, so the
    /// change is the agent's to keep and the file replaces the built-in from then on. Returns
    /// the file's text, or `None` when there is no such habit or the file can't be written.
    fn write_out_builtin_habit(&self, id: &str, path: &std::path::Path) -> Option<String> {
        let rec = self.store.get_record(KIND_HABITS, id).ok().flatten()?;
        let mut frontmatter: std::collections::BTreeMap<String, String> = rec
            .body
            .get("frontmatter")?
            .as_object()?
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
            .collect();
        if let Some(last) = rec.body.get("lastRun").and_then(Value::as_str) {
            frontmatter
                .entry("last_run".into())
                .or_insert_with(|| last.to_string());
        }
        let body = rec.body.get("body").and_then(Value::as_str).unwrap_or("");
        let head: String = frontmatter
            .iter()
            .map(|(k, v)| format!("{k}: {v}\n"))
            .collect();
        let text = format!("---\n{head}---\n{body}");
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(path, &text).ok()?;
        Some(text)
    }

    fn tune_habit(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`tune_habit` changes the agent's own habits, so it needs Family trust; this turn has {}",
                trust_str(ctx.trust)
            ));
        }
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        let root = self
            .bundle_root
            .as_ref()
            .ok_or_else(|| "this runtime has no bundle to edit habits in".to_string())?;
        let path = root.join("habits").join(format!("{id}.md"));
        let text = std::fs::read_to_string(&path)
            .ok()
            .or_else(|| self.write_out_builtin_habit(id, &path))
            .ok_or_else(|| {
                let known: Vec<String> = self
                    .store
                    .list(KIND_HABITS)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| r.id)
                    .collect();
                format!(
                    "no habit `{id}` (habits/{id}.md); your habits: {}",
                    known.join(", ")
                )
            })?;
        let mut changes: Vec<(&str, String)> = Vec::new();
        for key in ["cadence", "after_activity", "status"] {
            let Some(v) = input.get(key) else { continue };
            let v = v
                .as_str()
                .ok_or_else(|| format!("`{key}` must be a string"))?
                .trim()
                .to_string();
            match key {
                "cadence" if !v.is_empty() => {
                    ScheduleExpr::parse(&v).map_err(|e| {
                        format!("`cadence` `{v}` isn't a rhythm ({e}); use an interval like `30m` or a cron like `0 4 * * *`")
                    })?;
                }
                "after_activity" if !v.is_empty() && parse_interval_ms(&v).is_none() => {
                    return Err(format!(
                        "`after_activity` `{v}` isn't a duration; use one like `10m` or `1h`"
                    ));
                }
                "status" if v != "active" && v != "paused" => {
                    return Err(format!("`status` is `active` or `paused`, not `{v}`"));
                }
                _ => {}
            }
            changes.push((key, v));
        }
        if changes.is_empty() {
            return Err("pass at least one of `cadence`, `after_activity` or `status`".into());
        }
        let updated = set_frontmatter(&text, &changes)
            .ok_or_else(|| format!("habits/{id}.md has no `---` frontmatter to change"))?;
        std::fs::write(&path, updated).map_err(|e| format!("cannot write habits/{id}.md: {e}"))?;
        sync_bundle_habits_dir(root, &self.store).map_err(|e| e.to_string())?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        let now_ms = self.clock.now_ms();
        let rec = self
            .store
            .get_record(KIND_HABITS, id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("habits/{id}.md no longer syncs as a habit; check its frontmatter")
            })?;
        let due = self.store.habit_due(&rec, now_ms);
        let next = match (extract_habit_status(&rec.body), due.next_ms) {
            ("paused", _) => {
                "paused: it runs only with run_habit_now until you set status active".into()
            }
            (_, Some(at)) => format_iso8601_utc(at.max(now_ms)),
            (_, None) if due.after_activity_ms.is_some() => {
                "after the next conversation settles".into()
            }
            (_, None) => "never on its own: it has no cadence or after_activity".to_string(),
        };
        Ok(json!({
            "id": id,
            "changed": changes.iter().map(|(k, v)| json!({*k: v})).collect::<Vec<_>>(),
            "rhythm": due.rhythm(),
            "status": extract_habit_status(&rec.body),
            "next_run": next,
            "note": "paid habit turns still count against habitPaidTurnsPerDay; list_scheduled_tasks shows the day's budget",
        })
        .to_string())
    }

    fn run_habit_now(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        need_friend("run_habit_now", ctx)?;
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        if ctx.session_id == format!("habit:{id}") || ctx.subagent_depth >= 2 {
            return Err(format!(
                "refusing recursive trigger of habit `{id}` from session `{}`",
                ctx.session_id
            ));
        }
        // A habit runs with the trust it declares (Family by default) and its summary comes back
        // to this turn, so a turn may only trigger one that runs with no more trust than it has.
        if let Some(rec) = self
            .store
            .get_record(KIND_HABITS, id)
            .map_err(|e| e.to_string())?
        {
            let habit_trust =
                resolve_habit_trust(&rec.body).map_err(|e| format!("habit `{id}`: {e}"))?;
            if habit_trust > ctx.trust {
                return Err(format!(
                    "habit `{id}` runs with {} trust, more than this {}-trust turn has, so it can't \
                     be triggered from here; it still runs on its own schedule",
                    crate::format_trust(habit_trust),
                    crate::format_trust(ctx.trust)
                ));
            }
        }
        let runner = self
            .runner
            .get()
            .ok_or_else(|| format!("no live model executor is attached to run habit `{id}`"))?;
        let outcome = runner.run_habit_now(id)?;
        let payload = json!({
            "ran": true,
            "habit_id": outcome.habit_id,
            "status": outcome.status,
            "steps": outcome.steps,
            "summary": outcome.summary,
            "receipt": outcome.receipt,
        });
        Ok(self.scrub(&payload))
    }
}

impl ToolExecutor for ScheduleTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "schedule_task",
                "Schedule a reminder or recurring task that wakes you later, or when an event happens. Needs title, prompt and one of run_at, in_minutes, every_minutes, cron (UTC unless time_zone says) or on_event. With time_zone, run_at and cron are that zone's local time (`9am`, daylight saving and all). target_sense and target_conversation_id say where to report. urgency decides quiet hours: `now` (one-shot default) runs on time, `today` waits only if they end today, `batch` (recurring default) waits until they end. To hold a message for someone asleep, make it one-shot `batch` at the latest time.",
                json!({
                    "type": "object",
                    "required": ["title", "prompt"],
                    "properties": {
                        "title": {"type": "string", "description": "Short human-readable title for the reminder or scheduled task."},
                        "prompt": {"type": "string", "description": "Instructions or reminder context executed when the task wakes up."},
                        "run_at": {"type": "string", "description": "One-shot ISO-8601 UTC timestamp (for example `2026-12-10T17:00:00Z`). Mutually exclusive with `in_minutes`, `every_minutes`, and `cron`."},
                        "in_minutes": {"type": "integer", "minimum": 1, "description": "One-shot delay in minutes from the current time. Mutually exclusive with `run_at`, `every_minutes`, and `cron`."},
                        "every_minutes": {"type": "integer", "minimum": 1, "description": "Recurring interval in minutes. Mutually exclusive with `run_at`, `in_minutes`, and `cron`."},
                        "cron": {"type": "string", "description": "Recurring 5-field UTC cron expression (`min hour dom month dow`, for example `0 9 * * 1-5`). Mutually exclusive with `run_at`, `in_minutes`, and `every_minutes`."},
                        "time_zone": {"type": "string", "description": "Optional: read `run_at` and `cron` as local time here: an IANA zone (`Europe/London`) or a friend's id or name for their time (\"9am Sam's time\" is `run_at: \"9am\", time_zone: \"Sam\"`). `run_at` is then `HH:MM` or `9am` (next occurrence) or `2026-12-21T09:00`."},
                        "target_sense": {"type": "string", "description": "Optional connected sense id (for example `teams`, `imessage`, `mail`) paired with `target_conversation_id` for proactive delivery."},
                        "target_conversation_id": {"type": "string", "description": "Optional destination conversation, chat, or peer id paired with `target_sense`."},
                        "on_event": {"type": "string", "description": "Wake when an event matches this regex, spending no turn while you wait. Each event is one line, `<source> <subject> <what happened>`: `github ourostack/ouroboros#2857 check_suite completed success`, `github ourostack/ouroboros#2857 pull_request closed merged`, `appstore Anyhoo appStoreVersionAppVersionStateUpdated IN_REVIEW -> READY_FOR_DISTRIBUTION`, `tailscale aris-mac-mini online`, `a2a Ouroboros dark aris-mac-mini` (an A2A peer stopped answering; you are woken for that anyway). Wakes once unless max_wakes says more; expires_in_minutes defaults to a day, and you hear if nothing matched by then."},
                        "max_wakes": {"type": "integer", "minimum": 1, "maximum": 100, "description": "With on_event: how many matching events wake you before it stops (default 1)."},
                        "expires_in_minutes": {"type": "integer", "minimum": 1, "maximum": 43200, "description": "With on_event: when to stop watching (default 1440)."},
                        "debounce_seconds": {"type": "integer", "minimum": 0, "maximum": 3600, "description": "With on_event: gather events this close together into one wake."},
                        "urgency": {"type": "string", "enum": ["now", "today", "batch"], "description": "Optional: whether this may wait out quiet hours (those of the person a 1:1 target chat reaches, else the owner's). `now` runs on time regardless (default for one-shot reminders); `today` waits only when quiet hours end the same day; `batch` waits until they end (default for recurring tasks). A one-shot `today` or `batch` task is held for that person (your owner when there is no target chat): once they write after 3h or more of silence it goes out then, if it is due within 12h. Use `now` for anything tied to its time."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "list_scheduled_tasks",
                "List scheduled tasks and habits with each one's next run, urgency and latest receipt, the pause flag and today's remaining habit turns. Monitors (`shell` with wake_on) are tasks with status `watching` and a `monitor` saying what they wait for. include_completed defaults to true.",
                json!({
                    "type": "object",
                    "properties": {
                        "include_completed": {"type": "boolean", "description": "Whether to include completed, cancelled, and interrupted tasks (default `true`)."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "cancel_scheduled_task",
                "Cancel a scheduled task by id so it doesn't run again; cancelling a monitor also stops its job. Habit files under `habits/` are not touched.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Identifier of the scheduled task to cancel."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "tune_habit",
                "Change one of your habits' rhythm: speed it up or slow it down (`cadence`), have it run once people have gone quiet after messaging you (`after_activity`), or pause and resume it (`status`). Only the keys you pass change in `habits/<id>.md`; pass \"\" to drop a rhythm. Returns the habit's rhythm and when it runs next. To run one now, use `run_habit_now`.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Habit identifier (stem of `habits/<id>.md`)."},
                        "cadence": {"type": "string", "description": "How often it runs: an interval (`30m`, `6h`, `1d`) or a 5-field UTC cron (`0 4 * * *`). \"\" drops it."},
                        "after_activity": {"type": "string", "description": "Run once people have been quiet this long after messaging you (`10m`), at most once per conversation. \"\" drops it."},
                        "status": {"type": "string", "enum": ["active", "paused"], "description": "`paused` stops it until you set `active` again."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "run_habit_now",
                "Run one habit (the stem of `habits/<id>.md`) now as its own turn, record a receipt in `habit_receipts` and return it.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Synced habit identifier (stem of `habits/<id>.md`, for example `morning-check`)."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "schedule_task" => self.schedule_task(&call.input, ctx),
            "list_scheduled_tasks" => self.list_scheduled_tasks(&call.input),
            "cancel_scheduled_task" => self.cancel_scheduled_task(&call.input, ctx),
            "run_habit_now" => self.run_habit_now(&call.input, ctx),
            "tune_habit" => self.tune_habit(&call.input, ctx),
            other => Err(format!(
                "unknown schedule tool `{other}` in session {}",
                ctx.session_id
            )),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}

/// `text` with each `key: value` in `changes` set in its leading `---` frontmatter: replaced
/// where the key is, added where it isn't, removed when the value is empty. `None` without
/// frontmatter.
fn set_frontmatter(text: &str, changes: &[(&str, String)]) -> Option<String> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    let (fm, tail) = rest.split_at(end);
    let mut lines: Vec<String> = fm.lines().map(str::to_string).collect();
    for (key, value) in changes {
        let at = lines
            .iter()
            .position(|l| l.split_once(':').is_some_and(|(k, _)| k.trim() == *key));
        match (at, value.is_empty()) {
            (Some(i), true) => {
                lines.remove(i);
            }
            (Some(i), false) => lines[i] = format!("{key}: {value}"),
            (None, false) => lines.push(format!("{key}: {value}")),
            (None, true) => {}
        }
    }
    Some(format!("---\n{}{tail}", lines.join("\n")))
}
