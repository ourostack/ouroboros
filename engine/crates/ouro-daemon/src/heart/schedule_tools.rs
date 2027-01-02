//! Agent tools for handing off long jobs (`hand_off`, kept in [`crate::heart::hand_off`]),
//! scheduling durable one-shot reminders and recurring autonomous tasks,
//! inspecting synced habits, pausing and resuming watches, cancelling scheduled tasks, and manually
//! triggering a synced habit (`schedule_task`, `list_scheduled_tasks`, `cancel_scheduled_task`,
//! `run_habit_now`).

use super::{coding_tools, hand_off};
use crate::hands::tools::{CopiesSlot, others};
use crate::heart::cards::is_card;
use crate::heart::copies::{For, Place, Watch, abroad, home_name, machines};
use crate::heart::scheduler::{
    habit_cancelled, manual_habit_trust, resolve_task_trust, will_run_as_guest,
};
use crate::heart::{asks, monitors};
use crate::heart::{habit_pause, watch_pause};
use crate::proprioception::shown::{READ_BY, Shown};
use crate::proprioception::steering::Steering;
use crate::senses::events::Coverage;
use ouro_arc::{
    ArcStore, CronExpr, HabitReceipt, JobMonitor, KIND_HABITS, KIND_JOB_MONITORS, ScheduleExpr,
    ScheduledTask, TASK_PAUSED, TASK_WATCHING, WakeOn, extract_habit_status, format_iso8601_utc,
    parse_interval_ms, parse_iso8601_utc_ms, sync_bundle_habits_dir,
};
use ouro_core::given;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, OsRng, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust, random_hex,
};
use ouro_hands::alarms;
use ouro_sense_host::host::Host;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

const MAX_MINUTES_SCHEDULE: u64 = 525_600 * 10; // 10 years
const MS_PER_MINUTE: u64 = 60_000;
/// Where a cancelled watch's answer has the matched lines no turn has had.
const UNSENT_LINES: &str = "unsent_lines";
/// The same for those an earlier run of the command had printed too.
const UNSENT_REPEATS: &str = "unsent_repeats";
/// How many lines matched before those the answer has room for.
const UNSENT_LEFT_OUT: &str = "unsent_left_out";

/// How the agent gets a link that another session put in a task.
const WHOLE_TASK: &str = "Where a link reads [REDACTED:link-key], its key lets anyone in; \
    list_scheduled_tasks with the task's `id` shows it whole. Copy a prompt from there.";

/// The same for a cancelled watch's lines, when this machine's record of it may lack them.
const WHOLE_LINES: &str = "Where a link reads [REDACTED:link-key], its key lets anyone in; \
    cancelling this again from the chat in `created_by_session` shows it whole, and so does \
    list_scheduled_tasks with the watch's `id` on the machine that ran it.";

/// Said when a repeat is set: `next` is what a long run does to the one after it. somebody asked
/// for a 5 minute heartbeat, got 10 looks in 2.5 hours, and heard that 5 minutes is the soonest
/// only when they asked why.
fn soonest(next: &str) -> Value {
    json!(format!(
        "The soonest it runs, one run at a time: {next}. If somebody asked for this rhythm and its \
         runs may be long enough to slow it, tell them now how often it will really run. To keep \
         to it, have a run pass long work to a job of its own."
    ))
}

/// What a list shows of a task that comes from the job itself.
const FROM_JOB: [&str; 2] = ["asks", "coding_tool"];

const WHOLE_HABIT: &str = "Where a link reads [REDACTED:link-key], its key lets anyone in; \
    list_scheduled_tasks with the habit's `id` shows it whole in `last_receipt`.";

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
    sense_host: Arc<Mutex<Option<Host>>>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    runner: HabitRunnerSlot,
    bundle_root: Option<std::path::PathBuf>,
    event_relay: Option<crate::senses::events::Relay>,
    copies: CopiesSlot,
    jobs: Option<Arc<ouro_hands::JobManager>>,
    habit_write: Mutex<()>,
    is_card: IsCard,
    wakes: Arc<alarms::Wakes>,
    steering: Option<Arc<Steering>>,
}

/// Says whether a `track/slug` is a card on one of the agent's desks.
pub type IsCard = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Looks cards up on the desks of the agent in `root`.
pub fn cards_of(root: std::path::PathBuf) -> IsCard {
    Arc::new(move |id| is_card(&root, id))
}

/// The notes for those of `parts` in which a link's key is hidden.
fn hidden_note(parts: &[(&Value, &str)]) -> Option<String> {
    let hidden = |part: &Value| part.to_string().contains(ouro_core::redact::LINK_KEY);
    let notes = parts.iter().filter(|(part, _)| hidden(part));
    let notes: Vec<&str> = notes.map(|(_, note)| *note).collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// `fields` without those that say nothing.
fn said(mut fields: Value) -> Value {
    if let Some(fields) = fields.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    fields
}

/// `input[key]` as trimmed text, `None` when missing or blank.
pub(super) fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl ScheduleTools {
    pub fn new(store: Arc<ArcStore>, clock: Arc<dyn Clock>) -> Self {
        Self {
            wakes: hand_off::wakes_of(Arc::clone(&store)),
            steering: None,
            store,
            sense_host: Arc::default(),
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            on_arc_write: None,
            runner: HabitRunnerSlot::new(),
            bundle_root: None,
            event_relay: None,
            copies: CopiesSlot::default(),
            jobs: None,
            habit_write: Mutex::new(()),
            is_card: Arc::new(|_| false),
        }
    }

    pub(crate) fn with_sense_host(mut self, host: Arc<Mutex<Option<Host>>>) -> Self {
        self.sense_host = host;
        self
    }

    pub(crate) fn with_jobs(mut self, jobs: Arc<ouro_hands::JobManager>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Reaches the watches the agent's other machines keep.
    pub fn with_copies(mut self, copies: CopiesSlot) -> Self {
        self.copies = copies;
        self
    }

    /// The bundle whose `habits/*.md` files `tune_habit` edits and `run_habit_now` rereads, and
    /// whose desks hold the cards.
    pub fn with_bundle_root(mut self, root: std::path::PathBuf) -> Self {
        self.is_card = cards_of(root.clone());
        self.bundle_root = Some(root);
        self
    }

    /// Says who reads a turn's chat, and so which tasks it may see.
    pub(crate) fn with_steering(mut self, steering: Option<Arc<Steering>>) -> Self {
        self.steering = steering;
        self
    }

    pub(crate) fn with_event_relay(mut self, relay: Option<crate::senses::events::Relay>) -> Self {
        self.event_relay = relay;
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

    /// Reads which cards and GitHub items an alarm is for.
    fn names(&self) -> alarms::Names<'_> {
        alarms::Names {
            redactor: &self.redactor,
            is_card: &*self.is_card,
            wakes: &*self.wakes,
        }
    }

    /// `text` in brief, its links whole: for the session it came from.
    fn brief(&self, text: &str) -> String {
        alarms::brief(&self.redactor, text)
    }

    /// `text` in brief, with working links only when it is the session's `own`.
    fn brief_for(&self, text: &str, own: bool) -> String {
        alarms::brief_for(&self.redactor, text, own)
    }

    /// `task` as a list shows it: what it is, when it runs next and how it last went. Its links
    /// are whole, so hide their keys from a session it isn't from.
    fn brief_task(
        &self,
        task: &ScheduledTask,
        status: &str,
        machine: Option<&str>,
        watch: Option<&JobMonitor>,
    ) -> Value {
        let (title, prompt) = (self.brief(&task.title), self.brief(&task.prompt));
        let last = self.store.latest_habit_receipt(&task.id).ok().flatten();
        said(json!({
            "id": task.id,
            "prompt": (prompt != title).then_some(prompt),
            "title": title,
            "status": status,
            "enabled": (!task.enabled).then_some(false),
            "schedule": self.brief(&task.schedule),
            "really": self.really(task, status),
            "next_run_utc": task.next_run_ms.map(format_iso8601_utc),
            "last_run_utc": task.last_run_ms.map(format_iso8601_utc),
            "last_outcome": last.map(|r| r.outcome),
            "target_sense": task.target_sense,
            "target_conversation_id": task.target_conversation_id,
            "machine": machine,
            "asks": hand_off::of(&self.store, &task.id).and_then(|job| job.question),
            "coding_tool": hand_off::of(&self.store, &task.id).and_then(|job| job.tool).map(|run| said(json!({
                "name": run.name,
                "cwd": run.cwd,
                "shows": (!run.text.is_empty()).then(|| self.brief(&run.text)),
            }))),
            "stands_still": hand_off::of(&self.store, &task.id).and_then(|job| job.held),
            "watch": watch.map(|m| said(json!({
                "wake_on": m.wake_on,
                "job_id": (m.wake_on != WakeOn::Event).then_some(&m.job_id),
                "command": (m.wake_on != WakeOn::Event).then(|| self.brief(&m.command)),
                "pattern": m.pattern.as_deref().map(|p| self.brief(p)),
                "wakes_left": m.max_wakes.saturating_sub(m.wakes),
                "expires_utc": format_iso8601_utc(m.expires_at_ms),
            }))),
        }))
    }

    /// How a live repeating `task` really runs, when its own runs hold it up.
    fn really(&self, task: &ScheduledTask, status: &str) -> Option<String> {
        if task.one_shot || !matches!(status, "active" | "running") {
            return None;
        }
        let session = format!("scheduled:{}", task.id);
        self.held_up(&session, &task.schedule)
    }

    fn held_up(&self, session: &str, rhythm: &str) -> Option<String> {
        self.store
            .held_up_by_its_runs(session, rhythm, self.clock.now_ms())
            .ok()
            .flatten()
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
            .any(|key| given(input, key).is_some())
        {
            return Err("`on_event` wakes you when an event matches; leave out the timing".into());
        }
        let offset = self
            .bundle_root
            .as_deref()
            .and_then(|root| std::fs::metadata(ouro_arc::events_log_path(root)).ok())
            .map_or(0, |m| m.len());
        let now_ms = self.clock.now_ms();
        let payload = watch.register_event(&self.store, ctx, &self.names(), now_ms, offset)?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        let mut payload = payload;
        if let Some(pattern) = text(input, "on_event") {
            self.report_source(pattern, &mut payload);
        }
        let id = payload["watch_id"]
            .as_str()
            .ok_or("the event watch was registered, but its reply has no watch_id")?;
        let task = self
            .store
            .get_scheduled_task(id)
            .map_err(|error| {
                format!(
                    "event watch `{id}` was registered, but its wake recipient could not be read: \
                     {error}. Check `list_scheduled_tasks` before scheduling it again."
                )
            })?
            .ok_or_else(|| {
                format!("event watch `{id}` was registered, but its scheduled task is missing")
            })?;
        payload["wakes"] = json!(hand_off::wakes(&self.store, &task.body));
        Ok(self.scrub(&payload))
    }

    /// Whether `ctx`'s turn may see `task`: a guest's turn, only what its own chat scheduled.
    fn is_shown(&self, task: &ScheduledTask, ctx: &ToolContext) -> bool {
        alarms::visible_chat(&self.store, ctx)
            .is_none_or(|chat| task.created_by_session.as_ref() == Some(&chat))
    }

    /// [`machines`] of this agent.
    fn machines(&self) -> (Vec<(String, String)>, Option<String>) {
        let bundle = self.bundle_root.as_deref();
        bundle.map_or_else(Default::default, machines)
    }

    fn schedule_task(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("schedule_task")?;
        let title = text(input, "title")
            .ok_or_else(|| "`title` (non-empty string) is required".to_string())?;
        let prompt = text(input, "prompt")
            .ok_or_else(|| "`prompt` (non-empty string) is required".to_string())?;
        if let Some(watch) = ouro_hands::MonitorRequest::parse_event(input)? {
            ctx.needs_own("on_event")?;
            return self.watch_events(watch, input, ctx);
        }

        let run_at = text(input, "run_at");
        let in_minutes_val = given(input, "in_minutes").or_else(|| given(input, "delay_minutes"));
        let every_minutes_val = given(input, "every_minutes");
        let cron_str = text(input, "cron");

        let selectors = usize::from(run_at.is_some())
            + usize::from(in_minutes_val.is_some())
            + usize::from(every_minutes_val.is_some())
            + usize::from(cron_str.is_some());
        if selectors != 1 {
            return Err(
                "pass exactly one of `run_at`, `in_minutes`, `every_minutes`, or `cron`; minutes start at 1".into(),
            );
        }

        let target_sense = text(input, "target_sense").map(str::to_string);
        let target_conversation_id = text(input, "target_conversation_id").map(str::to_string);
        if target_sense.is_some() != target_conversation_id.is_some() {
            return Err(
                "`target_sense` and `target_conversation_id` must be provided together".into(),
            );
        }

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
                    crate::local_time::local_time_ms(tz, "run_at", ts, now_ms)?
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
        } else if let Some(v) = in_minutes_val {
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
        } else if let Some(v) = every_minutes_val {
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
            created_by_session: Some(match ctx.trust.is_guest() {
                true => ouro_hands::chat_of(Some(&self.store), ctx),
                false => ctx.session_id.clone(),
            }),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(now_ms),
            trust: Some(ctx.trust.as_str().into()),
            machine_id: self.store.machine(),
            peer_warnings: Default::default(),
            cut_off_sessions: Vec::new(),
        };

        let source = self.store.tool_source(ctx, now_ms);
        // Before the task exists, so it can't come due unknown to its job.
        hand_off::scheduled(&self.store, &ctx.session_id, &task.id)?;
        self.store
            .create_local_task(&task, Some(&source))
            .map_err(|e| e.to_string())?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }

        let mut payload = json!({
            "scheduled": true,
            "task": task,
            "next_run_utc": format_iso8601_utc(next_run_ms),
            "wakes": hand_off::wakes(&self.store, &task),
        });
        if !one_shot {
            payload["rhythm"] =
                soonest("a run that takes longer holds up the next until it's over");
        }
        if let Some((tz, whose)) = &zone {
            payload["next_run_local"] =
                json!(crate::local_time::local_label(tz, next_run_ms, whose));
        }
        alarms::add_related(
            &self.store,
            ctx,
            &self.names(),
            now_ms,
            &task,
            None,
            &mut payload,
        );
        Ok(self.scrub(&payload))
    }

    /// Hides the keys of the links in `task` unless `ctx`'s chat made it. Says whether it did.
    fn hide_keys(&self, task: &mut ScheduledTask, ctx: &ToolContext) -> bool {
        let own = alarms::made_here(&self.store, task, ctx);
        if !own {
            task.title = ouro_core::redact::hide_link_keys(&task.title);
            task.prompt = ouro_core::redact::hide_link_keys(&task.prompt);
            // A watch's holds its pattern.
            task.schedule = ouro_core::redact::hide_link_keys(&task.schedule);
        }
        own
    }

    fn coding_tools(&self) -> Option<coding_tools::Tools> {
        Some(coding_tools::Tools {
            root: self.bundle_root.clone()?,
            jobs: Arc::clone(self.jobs.as_ref()?),
            redactor: Arc::clone(&self.redactor),
        })
    }

    /// Cancels job `id`, which a coding tool does, and stops the tool.
    fn cancel_coding_tool(
        &self,
        id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let held = coding_tools::hold(id);
        let scanning = monitors::scanning();
        hand_off::cancelled(&self.store, &held, id)?;
        let task = self.store.cancel_scheduled_task(id);
        let mut task = task.map_err(|e| e.to_string())?;
        // The tool may take minutes to stop, and no scan can start it again now.
        drop(scanning);
        let (now_ms, tools) = (self.clock.now_ms(), self.coding_tools());
        let job = hand_off::stop(&self.store, &held, now_ms, id, tools.as_ref(), cancel);
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        let mut payload = json!({"cancelled": true, "job": job});
        if !self.hide_keys(&mut task, ctx) {
            payload["job"] = hand_off::hide_from_others(&self.store, id, &payload["job"]);
        }
        payload["task"] = json!(task);
        let notes = [
            (&payload["task"], WHOLE_TASK),
            (&payload["job"], hand_off::WHOLE_JOB),
        ];
        if let Some(note) = hidden_note(&notes) {
            payload["hidden"] = json!(note);
        }
        Ok(self.scrub(&payload))
    }

    fn hand_off(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let now_ms = self.clock.now_ms();
        let host = self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let tools = self.coding_tools();
        let done = hand_off::call(
            &self.store,
            host.as_ref(),
            self.bundle_root.as_deref(),
            &self.redactor,
            now_ms,
            input,
            ctx,
            tools.as_ref(),
            cancel,
        )
        .map_err(|e| self.redactor.redact(&e))?;
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        Ok(self.scrub(&done))
    }

    fn list_scheduled_tasks(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let input = &call.input;
        let include_completed = input["include_completed"].as_bool().unwrap_or(false);
        let asked = text(input, "id");
        let mut left_out = std::collections::BTreeMap::<String, usize>::new();
        let now_ms = self.clock.now_ms();
        let paused = self.store.flag("paused").unwrap_or(false);
        // Read before the tasks: one that ends meanwhile isn't taken for another machine's.
        let mut monitors = monitors::all(&self.store);
        let mut all_tasks = self
            .store
            .list_scheduled_tasks()
            .map_err(|e| e.to_string())?;
        all_tasks.retain(|task| self.is_shown(task, ctx));
        let may = self.shown_to(ctx, now_ms);
        let mut held = std::collections::HashSet::new();
        all_tasks.retain(|task| {
            let shown = may.task(&self.store, task);
            if !shown {
                held.insert(task.id.clone());
            }
            shown
        });
        all_tasks.retain(|task| hand_off::is_shown(task, ctx.trust));
        all_tasks.retain(|task| !habit_pause::awaiting_file(task));
        let woken = hand_off::woken(&self.store, &all_tasks).map_err(|e| e.to_string())?;
        let (machines, _) = self.machines();
        // One no copy goes by is shown as it was given.
        let machine = |home: &str| home_name(home, &machines).unwrap_or(home).to_string();
        let mut scheduled_tasks = Vec::new();
        // A watch another machine made since is known only from its notes.
        let copies = self.copies.get().filter(|_| !ctx.trust.is_guest());
        let mut unknown_here = copies.map_or_else(Vec::new, |c| c.watches_elsewhere());
        unknown_here.retain(|(id, ..)| !held.contains(id) && all_tasks.iter().all(|t| t.id != *id));
        // An older build there sends them whole.
        for (_, title, _) in &mut unknown_here {
            *title = ouro_core::redact::hide_link_keys(title);
        }
        for mut task in all_tasks {
            if asked.is_some_and(|id| id != task.id) {
                continue;
            }
            let monitor = monitors.remove(&task.id);
            let pause_details = monitor
                .as_ref()
                .map(|m| watch_pause::describe(&self.store, m))
                .transpose()
                .map_err(|e| e.to_string())?
                .or_else(|| copies.and_then(|c| c.watch_pause(&task.id)))
                .filter(|pause| may.pause(&self.store, pause));
            // A watch's record here says how it is only when this machine keeps it.
            let kept_by = monitor
                .as_ref()
                .and_then(|m| monitors::kept_by(&self.store, &task, m));
            let (mut unconfirmed, mut waking) = (None, false);
            let theirs = kept_by.map(|by| {
                self.copies
                    .get()
                    .map_or((by.clone(), None, false), |copies| {
                        let watch = copies.watch(&by, &task.id, task.created_at_ms);
                        unconfirmed = watch.cancelled.then(|| watch.unconfirmed());
                        waking = watch.waking;
                        (watch.on, watch.runs, watch.paused)
                    })
            });
            // Its time is up wherever it ran, whether or not that machine can be heard.
            let expired = !waking && monitor.as_ref().is_some_and(|m| now_ms >= m.expires_at_ms);
            // Between two wakes a watch's task has ended and the watch goes on.
            let last = |m: &JobMonitor| m.done || m.wake.as_ref().is_some_and(|w| w.last);
            let over = task.status == "cancelled"
                || !matches!(
                    task.status.as_str(),
                    "active" | "running" | TASK_WATCHING | TASK_PAUSED
                ) && monitor.as_ref().is_some_and(last);
            let status = match &theirs {
                _ if unconfirmed.is_some() => "cancelled",
                // One cancelled here may still run there: an older build didn't pass it on.
                Some((_, Some(true), true)) => TASK_PAUSED,
                Some((_, Some(true), false)) if expired => "ended",
                Some((_, Some(true), false)) => TASK_WATCHING,
                Some(_) if over => task.status.as_str(),
                Some(_) if expired => "ended",
                Some((_, None, _)) => "unknown",
                Some((_, Some(false), _)) => "ended",
                None if expired
                    && task.status == TASK_WATCHING
                    && monitor.as_ref().is_some_and(|m| m.wake.is_none()) =>
                {
                    "ended"
                }
                None if !over
                    && monitor.is_some()
                    && !task.enabled
                    && task.status != TASK_PAUSED =>
                {
                    TASK_WATCHING
                }
                None => task.status.as_str(),
            };
            if matches!(status, TASK_PAUSED | TASK_WATCHING) {
                task.enabled = status == TASK_WATCHING;
                task.next_run_ms = None;
            }
            let machine = theirs.as_ref().map_or_else(
                || task.machine_id.as_deref().map(machine),
                |(on, ..)| Some(machine(on)),
            );
            let is_active = matches!(
                status,
                "active" | "running" | TASK_WATCHING | TASK_PAUSED | "unknown"
            );
            let own = alarms::made_here(&self.store, &task, ctx);
            if !is_active && asked.is_none() {
                // An agent finishes hundreds, and all of them whole don't fit in a prompt.
                if include_completed {
                    scheduled_tasks.push(json!({
                        "id": task.id,
                        "title": self.brief_for(&task.title, own),
                        "status": status,
                        "last_run_utc": task.last_run_ms.map(format_iso8601_utc),
                        "machine": machine,
                    }));
                    if let (Some(job), Some(task)) = (&unconfirmed, scheduled_tasks.last_mut()) {
                        task["job"] = json!(job);
                    }
                } else {
                    *left_out.entry(status.to_string()).or_default() += 1;
                }
                continue;
            }
            let runs_as = (is_active && !ctx.trust.is_guest() && will_run_as_guest(&task)).then_some(
                "a turn with Friend trust or lower, which can't open your private folders; if you made this for yourself (`id` shows the session it came from), schedule it again here, then cancel this one",
            );
            let wakes = woken.get(&task.id).filter(|_| is_active);
            let wakes = wakes.map(|job| hand_off::wakes_only(&self.store, job, ctx));
            if asked.is_none() {
                let (machine, watch) = (machine.as_deref(), monitor.as_ref());
                let mut brief = self.brief_task(&task, status, machine, watch);
                if let Some(pause) = &pause_details {
                    brief["pause"] = pause.clone();
                }
                if let Some(how) = runs_as {
                    brief["runs_as"] = json!(how);
                }
                if let Some(whom) = wakes {
                    brief["wakes"] = json!(whom);
                }
                scheduled_tasks.push(match own {
                    true => brief,
                    false => ouro_core::redact::hide_link_keys_in(&brief),
                });
                continue;
            }
            let last_receipt = self.store.latest_habit_receipt(&task.id).ok().flatten();
            let mut whole = json!({
                "id": task.id,
                "title": task.title,
                "prompt": task.prompt,
                "schedule": task.schedule,
                "really": self.really(&task, status),
                "next_run_ms": task.next_run_ms,
                "next_run_utc": task.next_run_ms.map(format_iso8601_utc),
                "last_run_ms": task.last_run_ms,
                "last_run_utc": task.last_run_ms.map(format_iso8601_utc),
                "enabled": task.enabled,
                "one_shot": task.one_shot,
                "wrote": hand_off::wrote(&self.store, &task.id, task.machine_id.as_deref()),
                "status": status,
                "target_sense": task.target_sense,
                "target_conversation_id": task.target_conversation_id,
                "created_by_session": task.created_by_session,
                "runs_as": runs_as,
                "wakes": wakes,
                "machine": machine,
                "job": unconfirmed,
                "last_receipt": last_receipt,
                "asks": hand_off::of(&self.store, &task.id).and_then(|job| job.question),
                "coding_tool": hand_off::of(&self.store, &task.id).and_then(|job| job.tool).map(|run| json!({
                    "name": run.name,
                    "cwd": run.cwd,
                    "shows": run.text,
                })),
                "stands_still": hand_off::of(&self.store, &task.id).and_then(|job| job.held),
                "watch": monitor.map(|m| {
                    let mut monitor = json!(m);
                    if let Some((_, runs, _)) = theirs {
                        let ended = (status == "ended").then_some(true);
                        monitor["done"] = json!(ended.or(runs.map(|runs| !runs)));
                    }
                    // What the job printed is for turns with the watch's trust, as in a cancel's
                    // answer.
                    if ctx.trust.is_guest()
                        && resolve_task_trust(&task) > ctx.trust
                        && let Some(fields) = monitor.as_object_mut()
                    {
                        fields.remove("matched");
                        fields.remove("repeats");
                        fields.remove("to_repeat");
                        fields.remove("wake");
                    }
                    monitor
                }),
            });
            if let Some(pause) = pause_details {
                whole["pause"] = pause;
            }
            if !own {
                for from_job in FROM_JOB {
                    whole[from_job] = ouro_core::redact::hide_link_keys_in(&whole[from_job]);
                }
            }
            scheduled_tasks.push(whole);
        }

        let noted = |id: &str, title: &str, watch: &Watch| {
            let status = if watch.cancelled {
                "cancelled"
            } else if watch.runs == Some(true) && watch.paused {
                TASK_PAUSED
            } else if !watch.waking && watch.expires_at_ms.is_some_and(|at| now_ms >= at) {
                "ended"
            } else if watch.runs == Some(true) {
                TASK_WATCHING
            } else {
                "unknown"
            };
            let mut task = json!({
                "id": id,
                "title": title,
                "status": status,
                "machine": watch.on,
            });
            if watch.cancelled {
                task["job"] = json!(watch.unconfirmed());
            }
            let pause = copies.and_then(|c| c.watch_pause(id));
            if let Some(pause) = pause.filter(|pause| may.pause(&self.store, pause)) {
                task["pause"] = pause;
            }
            task
        };
        if asked.is_none() {
            unknown_here.retain(|(id, title, watch)| {
                let task = noted(id, &self.brief(title), watch);
                let status = task["status"].as_str().unwrap_or_default();
                let over = matches!(status, "cancelled" | "ended");
                if over && !include_completed {
                    *left_out.entry(status.to_string()).or_default() += 1;
                    return false;
                }
                scheduled_tasks.push(task);
                true
            });
        }

        if asked.is_some()
            && let Some(task) = scheduled_tasks.pop()
        {
            let from_job = json!(FROM_JOB.map(|key| &task[key]));
            let mut payload = json!({"now_ms": now_ms, "scheduled_tasks": [task]});
            if let Some(note) = hidden_note(&[(&from_job, hand_off::WHOLE_JOB)]) {
                payload["hidden"] = json!(note);
            }
            return Ok(self.scrub(&payload));
        }

        let mut habit_records = self.store.list(KIND_HABITS).map_err(|e| e.to_string())?;
        // They are the agent's own, and say what it did in them.
        habit_records.retain(|habit| {
            !ctx.trust.is_guest() && may.session(&self.store, &format!("habit:{}", habit.id))
        });
        let mut habits = Vec::new();
        for rec in habit_records {
            if asked.is_some_and(|id| id != rec.id) {
                continue;
            }
            let mut push_habit = |mut habit: Value| {
                habit_pause::describe(&rec.body, &mut habit, asked.is_some());
                habits.push(habit);
            };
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
            let last_run_utc = effective_last.map(format_iso8601_utc);
            let next_run_utc = next_run_ms.map(format_iso8601_utc);
            let machine = rec.body["frontmatter"]["machine"].as_str().map(machine);
            let after_activity_minutes = due.after_activity_ms.map(|ms| ms / 60_000);
            let really = cadence
                .as_deref()
                .filter(|_| status == "active" && after_activity_minutes.is_none())
                .and_then(|cadence| self.held_up(&format!("habit:{}", rec.id), cadence));
            if asked.is_none() {
                push_habit(said(json!({
                    "id": rec.id,
                    "title": self.brief(&title),
                    "status": status,
                    "cadence": cadence,
                    "really": really,
                    "machine": machine,
                    "after_activity_minutes": after_activity_minutes,
                    "last_run_utc": last_run_utc,
                    "last_outcome": last_receipt.map(|r| r.outcome),
                    "next_run_utc": next_run_utc,
                })));
                continue;
            }
            push_habit(json!({
                "id": rec.id,
                "title": title,
                "status": status,
                "cadence": cadence,
                "really": really,
                "machine": machine,
                "after_activity_minutes": after_activity_minutes,
                "last_run_ms": effective_last,
                "last_run_utc": last_run_utc,
                "next_run_ms": next_run_ms,
                "next_run_utc": next_run_utc,
                "last_receipt": last_receipt,
            }));
        }

        if let Some(id) = asked {
            if let Some(habit) = habits.pop() {
                return Ok(self.scrub(&json!({"now_ms": now_ms, "habits": [habit]})));
            }
            let none = format!("no scheduled task or habit `{id}` found");
            let is_held = held.contains(id) || !may.session(&self.store, &format!("habit:{id}"));
            let Some(copies) = others(&self.copies, &call.id, ctx) else {
                return Err(none);
            };
            let (tool, from) = (For::ListScheduledTasks, &ctx.session_id);
            let mut whole = json!({"id": id});
            if let Some(who) = may.read_by() {
                whole[READ_BY] = json!(who);
            }
            let why = match copies.ask_elsewhere(tool, from, ctx.trust, &whole, cancel) {
                // An older build there doesn't know who reads this.
                Ok(_) if is_held => return Err(none),
                Ok((on, said)) => {
                    let mut said: Value = serde_json::from_str(&said).map_err(|e| e.to_string())?;
                    said["on"] = json!(on);
                    return Ok(self.scrub(&said));
                }
                Err(why) => why,
            };
            let Some((id, title, watch)) = unknown_here.iter().find(|(known, ..)| known == id)
            else {
                return Err(if why.is_empty() {
                    none
                } else {
                    format!("{none} on this machine; {why}")
                });
            };
            let mut task = noted(id, title, watch);
            task["not_whole"] = json!(why);
            return Ok(self.scrub(&json!({"now_ms": now_ms, "scheduled_tasks": [task]})));
        }

        let mut payload = json!({
            "now_ms": now_ms,
            "now_utc": format_iso8601_utc(now_ms),
            "paused": paused,
            "scheduled_tasks": scheduled_tasks,
            "habits": habits,
        });
        if self.copies.get().is_some_and(|c| c.misses_a_note()) {
            payload["incomplete"] = json!(
                "what another of your machines says can't be read here, so its watches may be missing"
            );
        }
        if !unknown_here.is_empty() {
            payload["elsewhere_note"] = json!(
                "a watch with no `watch` here is on another machine: `id` asks it and shows the watch whole"
            );
        }
        if !left_out.is_empty() {
            payload["left_out"] = json!(left_out);
            payload["left_out_note"] = json!(
                "tasks that are over, by status: include_completed true lists them, and id shows one whole"
            );
        }
        let mut tasks = payload["scheduled_tasks"].clone();
        let mut from_jobs = Vec::new();
        for task in tasks.as_array_mut().into_iter().flatten() {
            from_jobs.extend(FROM_JOB.map(|key| task[key].take()));
        }
        if let Some(note) = hidden_note(&[
            (&tasks, WHOLE_TASK),
            (&json!(from_jobs), hand_off::WHOLE_JOB),
        ]) {
            payload["hidden"] = json!(note);
        }
        Ok(self.scrub(&payload))
    }

    fn shown_to(&self, ctx: &ToolContext, now_ms: u64) -> Shown {
        self.bundle_root
            .as_ref()
            .map_or_else(Shown::default, |root| {
                Shown::to_call(&self.store, root, self.steering.as_deref(), ctx, now_ms)
            })
    }

    fn tune_watch(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("tune_watch")?;
        let _scanning = monitors::scanning();
        watch_pause::go_ahead(&self.store).map_err(|e| e.to_string())?;
        let pause = watch_pause::prepare(&self.store, input, ctx, self.clock.now_ms())?;
        if text(input, "status") == Some(TASK_PAUSED)
            && self.store.flag("paused").map_err(|e| e.to_string())?
            && pause.is_none()
        {
            return Err("A stop needs `pause_reason` and `pause_until`, as for tune_habit, so go-ahead can show what it paused.".into());
        }
        // Some models fill in every field, so a blank one is the same as none.
        let blank = |v: &Value| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
        let unused =
            |ids: &Value| blank(ids) || ids.as_array().is_some_and(|v| v.iter().all(blank));
        let Some(raw) = input.get("ids").filter(|ids| !unused(ids)) else {
            return self.tune_watch_one(input, ctx, pause.as_ref(), false, true);
        };
        if text(input, "id").is_some() {
            return Err("Give `id` or `ids`, not both.".into());
        }
        let raw = raw
            .as_array()
            .ok_or("Give a non-empty array of watch ids in `ids`.")?;
        let mut ids = Vec::new();
        for value in raw {
            let id = value
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or("Each `ids` entry must be a non-empty watch id.")?;
            if ids.contains(&id) {
                return Err(format!("Watch `{id}` occurs twice in `ids`; give it once."));
            }
            ids.push(id);
        }
        if !matches!(text(input, "status"), Some(TASK_PAUSED | TASK_WATCHING)) {
            return Err(
                "A group takes `status: paused` or `watching`. Restart a script by `id`.".into(),
            );
        }
        if text(input, "status") == Some(TASK_PAUSED) && pause.is_none() {
            return Err(
                "To pause a group, give `pause_reason` and `pause_until`, as for tune_habit."
                    .into(),
            );
        }
        let one = |id: &str| {
            let mut one = input.clone();
            one.as_object_mut().map(|v| v.remove("ids"));
            one["id"] = json!(id);
            one
        };
        // Validate every id before saving any pause or stopping any process.
        for id in &ids {
            self.tune_watch_one(&one(id), ctx, pause.as_ref(), true, false)?;
        }
        let mut changed = Vec::new();
        let mut already_paused = Vec::new();
        let mut results = Vec::new();
        for id in ids {
            match self.tune_watch_one(&one(id), ctx, pause.as_ref(), false, false) {
                Ok(reply) => {
                    let reply: Value = serde_json::from_str(&reply).map_err(|e| e.to_string())?;
                    if reply["changed"] == true {
                        changed.push(id);
                    } else if reply["status"] == TASK_PAUSED {
                        already_paused.push(id);
                    }
                    results.push(reply);
                }
                Err(e) => {
                    results.push(json!({"id":id,"error":e}));
                    return Err(self.scrub(&json!({
                        "changed_ids":changed,"already_paused_ids":already_paused,"results":results,
                        "note":"The preceding results were saved. Check list_scheduled_tasks and retry only failed or unprocessed ids."
                    })));
                }
            }
        }
        Ok(self.scrub(&json!({
            "changed_ids":changed, "already_paused_ids":already_paused, "results":results,
            "pause_group":pause.map(|p| p.id),
            "status":text(input,"status"),
            "changed":!changed.is_empty(),
            "note":format!("Saved {} changed watches; {} were already paused and kept their own pause. Each result says what its scheduler will do.", changed.len(), already_paused.len()),
        })))
    }

    fn tune_watch_one(
        &self,
        input: &Value,
        ctx: &ToolContext,
        group: Option<&watch_pause::Stop>,
        preview: bool,
        amend: bool,
    ) -> Result<String, String> {
        let id = text(input, "id")
            .ok_or("pass a watch `id`, or `ids` for several, from list_scheduled_tasks")?;
        let decision = watch_pause::decision(&self.store, ctx)?;
        if let Some(decision) = &decision {
            self.store
                .transaction(|tx| decision.check(tx, id))
                .map_err(|e| e.to_string())?;
        }
        let settings = ouro_hands::WatchSettings::parse(input)?;
        let (pause, restart) = match text(input, "status") {
            Some(TASK_PAUSED) => (Some(true), false),
            Some(TASK_WATCHING) => (Some(false), false),
            Some("restart") => (Some(false), true),
            None if !settings.is_empty() => (None, false),
            _ => {
                return Err(
                    "set `status` to `restart` to load a changed script, `paused`, or `watching` to resume, \
                     or give a setting to change: `max_wakes`, `expires_in_minutes`, `debounce_seconds`, \
                     `portable`, or `target_sense` with `target_conversation_id`"
                        .into(),
                );
            }
        };
        let elsewhere = |on: &str| format!("Watch `{id}` belongs to {on}. Run tune_watch there.");
        let Some(rec) = self
            .store
            .get_scheduled_task(id)
            .map_err(|e| e.to_string())?
            .filter(|t| self.is_shown(&t.body, ctx))
            .filter(|t| hand_off::is_shown(&t.body, ctx.trust))
        else {
            if !ctx.trust.is_guest()
                && let Some(copies) = self.copies.get()
                && let Some((_, _, watch)) =
                    copies.watches_elsewhere().iter().find(|(w, ..)| w == id)
            {
                return Err(elsewhere(&watch.on));
            }
            return Err(format!(
                "No watch `{id}` here. Check list_scheduled_tasks for its id and machine."
            ));
        };
        let mut task = rec.body;
        let saved = self
            .store
            .get_record(KIND_JOB_MONITORS, id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("`{id}` isn't a watch. Choose a watch from list_scheduled_tasks.")
            })?;
        let mut watch: JobMonitor =
            serde_json::from_value(saved.body).map_err(|e| e.to_string())?;
        if let Some(on) = monitors::kept_by(&self.store, &task, &watch) {
            return Err(elsewhere(&on));
        }
        if resolve_task_trust(&task) > ctx.trust {
            return Err(format!(
                "watch `{id}` runs with {} trust, more than this {}-trust turn has, so it can't be \
                 changed from here; a turn with that trust can change it",
                crate::format_trust(resolve_task_trust(&task)),
                crate::format_trust(ctx.trust)
            ));
        }
        let paused = task.status == TASK_PAUSED;
        let pause = pause.unwrap_or(paused);
        let new_reason = amend && paused && pause && group.is_some_and(|group| !group.with_agent);
        let tuned = !settings.is_empty();
        let last = watch.wake.as_ref().is_some_and(|w| w.last);
        let over = format!("Watch `{id}` has ended. Set a new watch instead.");
        let ended = watch.done
            || task.status == "cancelled"
            || (!paused
                && !matches!(task.status.as_str(), TASK_WATCHING | "active" | "running")
                && (last || watch.wake.is_none()));
        let again = restart
            && monitors::has_told_its_last(&task, &watch)
            && monitors::was_set_for(&self.store, &task, ctx);
        if ended && !again {
            return Err(over);
        }
        let jobs = self
            .jobs
            .as_deref()
            .ok_or("Run tune_watch in the daemon that keeps this watch.")?;
        if tuned {
            let no_command = watch.wake_on == WakeOn::Event
                || crate::hands::carry_on::behind(&watch.job_id, "").is_some();
            if (last || watch.ended.is_some()) && !restart {
                // One taken over undeclared needs what its first machine has.
                let next = if no_command || watch.copy_reason.is_some() {
                    "To go on, set a new one.".to_string()
                } else {
                    format!(
                        "To go on, give the settings again with `status` `restart` and `max_wakes` \
                         {} or more, and `expires_in_minutes` if it ran out of time; that runs its \
                         command from the top.",
                        watch.wakes.saturating_add(1)
                    )
                };
                return Err(format!(
                    "Watch `{id}` wasn't changed: it has stopped watching, and only its last \
                     wake is left. {next}"
                ));
            }
            if no_command && input["portable"] == json!(true) {
                return Err(format!(
                    "Watch `{id}` wasn't changed: it runs no command, so `portable` doesn't apply \
                     to it. Give the other settings without it."
                ));
            }
            let waking = monitors::wake_is_out(&self.store, &watch, &task);
            settings
                .apply(&mut task, &mut watch, waking, self.clock.now_ms())
                .map_err(|e| format!("Watch `{id}` wasn't changed: {e}."))?;
            // So a machine that took the watch over meanwhile hears of it, as of a pause.
            watch.settings_epoch = watch.settings_epoch.saturating_add(1);
        }
        if restart || pause != paused || tuned || new_reason {
            if pause && !paused {
                monitors::pause(jobs, &mut task, &mut watch)?;
                if let Some(group) = group
                    && let Some(position) = &mut watch.paused_from
                {
                    position.pause_group = Some(group.id.clone());
                }
            } else if paused && !pause {
                monitors::resume(&mut task, &mut watch, self.clock.now_ms())?;
            }
            if new_reason && let Some(group) = group {
                let position = watch.paused_from.as_mut().ok_or(
                    "The watch's saved position is missing. Check list_scheduled_tasks before changing its pause.",
                )?;
                position.pause_group = Some(group.id.clone());
                watch.control_epoch = watch.control_epoch.checked_add(1).ok_or(
                    "The watch's pause/resume counter overflowed; check list_scheduled_tasks.",
                )?;
            }
            if restart && !preview {
                let now_ms = self.clock.now_ms();
                monitors::start_afresh(jobs, &self.redactor, id, &mut task, &mut watch, now_ms)?;
            }
            if !preview {
                monitors::save_with_pause(
                    &self.store,
                    id,
                    saved.generation,
                    &watch,
                    Some((rec.generation, &task)),
                    group.filter(|_| pause && (!paused || new_reason)),
                    decision.as_ref(),
                )
                .map_err(|e| {
                    format!(
                        "Watch `{id}` wasn't changed: {e}. Check list_scheduled_tasks and retry."
                    )
                })?;
                if let Some(hook) = &self.on_arc_write {
                    hook();
                }
            }
        }
        let restarts;
        let note = if restart {
            if !preview {
                monitors::stop_old_job(jobs, id, &watch);
            }
            let when = if self.store.flag("paused").unwrap_or(false) {
                "once you are unpaused; until then the old copy is stopped and nothing watches"
            } else {
                "usually within seconds"
            };
            restarts = format!(
                "The command starts again by itself from the top, with the script as it is then, {when}. You need no other turn or call. If the old copy printed matching lines you haven't had, the latest {} wake you first, after any wake turn running now, and the command starts after that, unless they use the last wake. The id, expiry, wakes used and prompt stay the same.",
                monitors::MAX_MATCHED
            );
            restarts.as_str()
        } else if pause == paused && tuned {
            "Saved. The rest stays as it was."
        } else if pause {
            if !preview {
                monitors::stop_paused_job(jobs, id, &watch)
                .map_err(|e| format!("Pause saved, but the job may still be running: {e}. Retry tune_watch with status `paused`."))?;
            }
            "No wakes until you set status `watching`. The expiry stays the same."
        } else if paused && self.clock.now_ms() >= watch.expires_at_ms {
            "The watch expired while paused. The scheduler will settle it without restarting its command."
        } else if watch.resume_job {
            "The scheduler will read any remaining output and start the command afresh if needed. The script needs its own checkpoint to continue its work."
        } else {
            "The scheduler will continue from the saved position."
        };
        let mut reply = json!({
            "id": id, "status": if pause { TASK_PAUSED } else { TASK_WATCHING },
            "changed": restart || pause != paused || tuned || new_reason,
            "expires": format_iso8601_utc(watch.expires_at_ms),
            "note": note,
        });
        if !preview {
            let pause = watch_pause::describe(&self.store, &watch).map_err(|e| e.to_string())?;
            let may = self.shown_to(ctx, self.clock.now_ms());
            if may.pause(&self.store, &pause) {
                reply["pause"] = pause;
            }
        }
        if tuned {
            reply["max_wakes"] = json!(watch.max_wakes);
            reply["debounce_seconds"] = json!(watch.debounce_ms / 1_000);
            reply["portable"] = json!(watch.portable);
            reply["target_sense"] = json!(task.target_sense);
            reply["target_conversation_id"] = json!(task.target_conversation_id);
        }
        Ok(self.scrub(&reply))
    }

    fn cancel_scheduled_task(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        ctx.needs_friend("cancel_scheduled_task")?;
        let input = &call.input;
        let made_for_another = ctx.action_key.as_deref() == Some(call.id.as_str());
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        let decision = watch_pause::decision(&self.store, ctx)?;
        if let Some(decision) = &decision {
            self.store
                .transaction(|tx| decision.check(tx, id))
                .map_err(|e| e.to_string())?;
        }
        // Read before the task: one that ends meanwhile isn't taken for another machine's.
        let monitor = monitors::of(&self.store, id);
        let task = self
            .store
            .get_scheduled_task(id)
            .map_err(|e| e.to_string())?
            .filter(|task| self.is_shown(&task.body, ctx))
            .filter(|task| hand_off::is_shown(&task.body, ctx.trust));
        if decision.is_some() {
            let (Some(task), Some(monitor)) = (&task, &monitor) else {
                return Err("This stop review cannot find its watch here. Check list_scheduled_tasks before deciding again.".into());
            };
            if self.store.elsewhere()(task.body.machine_id.as_deref())
                || monitors::kept_by(&self.store, &task.body, monitor).is_some()
            {
                return Err("This watch moved to another machine. Leave it paused and make its decision there; this review cannot dispatch a foreign cancellation.".into());
            }
        }
        // A call made for another machine goes no further.
        let copies = self.copies.get().filter(|_| !made_for_another);
        let Some(task) = task else {
            let Some(copies) = copies else {
                let synced = |root: &std::path::PathBuf| Place::of(root).is_some();
                // Only a daemon can ask the others, and this turn may run without one.
                if !made_for_another && self.bundle_root.as_ref().is_some_and(synced) {
                    return Err(format!(
                        "Not cancelled. `{id}` isn't on this machine, and your other machines \
                         can't be asked from here, because this turn runs without your daemon."
                    ));
                }
                return Err(format!("scheduled_tasks/{id} not found"));
            };
            let done = copies.cancel_unknown(id, &ctx.session_id, ctx.trust, cancel)?;
            return Ok(self.scrub(&done));
        };
        // This machine's copy of another's job is only a copy: the job stops where it runs.
        if hand_off::of(&self.store, id).is_some()
            && self.store.elsewhere()(task.body.machine_id.as_deref())
        {
            let there = format!(
                "Not cancelled. Job `{id}` runs on another of your machines; cancel it there."
            );
            let done = copies
                .ok_or_else(|| there.clone())?
                .cancel_unknown(id, &ctx.session_id, ctx.trust, cancel)
                .map_err(|e| format!("{there}\n{e}"))?;
            let _scanning = monitors::scanning();
            self.store
                .cancel_scheduled_task(id)
                .map_err(|e| e.to_string())?;
            return Ok(self.scrub(&done));
        }
        if hand_off::of(&self.store, id).is_some_and(|job| job.tool.is_some()) {
            return self.cancel_coding_tool(id, ctx, cancel);
        }
        let mut job = None;
        let mut unsent = serde_json::Map::new();
        let mut runs_here = false;
        if let Some(monitor) = monitor {
            // One that ended by itself may still have its wake to run.
            let how = if monitor.done || monitor.ended.is_some() {
                "had already ended"
            } else {
                "stopped"
            };
            job = (monitor.wake_on != WakeOn::Event).then(|| how.to_string());
            if let Some(by) = monitors::kept_by(&self.store, &task.body, &monitor) {
                job = Some(if let Some(copies) = copies {
                    let watch = copies.watch(&by, id, task.body.created_at_ms);
                    match copies.cancel_watch(&watch, id, &ctx.session_id, ctx.trust, cancel) {
                        Ok(done) => {
                            for key in [UNSENT_LINES, UNSENT_REPEATS, UNSENT_LEFT_OUT] {
                                if let Some(lines) = done.get(key) {
                                    unsent.insert(key.into(), lines.clone());
                                }
                            }
                            done["job"].as_str().unwrap_or_default().to_string()
                        }
                        // It is over there, as after a cancel whose answer was lost, but may
                        // still keep lines no turn has had.
                        Err(e) if watch.runs == Some(false) => {
                            let why = e.why.split_once(". ").map_or(&*e.why, |(_, why)| why);
                            format!("had already ended on {}. {why}", watch.on)
                        }
                        Err(e) if e.unheard => copies.cancel_unheard(&watch, id)?,
                        Err(e) => return Err(e.why),
                    }
                } else if made_for_another {
                    return Err(
                        "Not cancelled. This watch belongs to another machine and can't be \
                         cancelled from this one, so its job may still be running there. Cancel \
                         it there."
                            .into(),
                    );
                } else {
                    crate::heart::copies::cancels::save(&self.store, id, &by, self.clock.now_ms())?;
                    let synced = |root: &std::path::PathBuf| Place::of(root).is_some();
                    let told = if self.bundle_root.as_ref().is_some_and(synced) {
                        "this turn runs without your daemon, which passes the cancel on when it runs"
                    } else {
                        "you aren't synced to it from here, so it isn't told"
                    };
                    format!(
                        "not confirmed stopped: this watch runs on another machine, and {told}."
                    )
                });
            } else {
                runs_here = true;
            }
        }
        // Never wait on another machine under the scan lock. Once cancelled locally a
        // concurrent scan must not be able to start the command again.
        let _scanning = monitors::scanning();
        let (was, mut task) = self
            .store
            .transaction(|tx| {
                if let Some(decision) = &decision {
                    decision.check(tx, id)?;
                }
                tx.cancel_scheduled_task_from(id)
            })
            .map_err(|e| e.to_string())?;
        hand_off::let_go_cancelled(&self.store, id);
        let noted = asks::note_cancel(&self.store, id, ctx.starting_session());
        if let Some(jobs) = self.jobs.as_deref().filter(|_| runs_here) {
            let root = self.bundle_root.as_deref();
            let now_ms = self.clock.now_ms();
            let found = monitors::end_cancelled(jobs, &self.redactor, root, &was, now_ms);
            let runs_with = resolve_task_trust(&was);
            let left_out = found.left_out.total();
            let count = found.lines.len() + found.repeats.len() + left_out;
            if ctx.trust.is_guest() && runs_with > ctx.trust {
                if count > 0 {
                    let why = format!(
                        "{count} matched lines no turn has had. This watch runs with {} trust, more \
                         than this {}-trust turn has, so they can't be shown here; a turn with that \
                         trust gets them by cancelling it again.",
                        crate::format_trust(runs_with),
                        crate::format_trust(ctx.trust)
                    );
                    unsent.insert(UNSENT_LINES.into(), json!(why));
                }
            } else {
                for (key, lines) in [(UNSENT_LINES, found.lines), (UNSENT_REPEATS, found.repeats)] {
                    if !lines.is_empty() {
                        unsent.insert(key.into(), json!(lines));
                    }
                }
                if left_out > 0 {
                    unsent.insert(UNSENT_LEFT_OUT.into(), json!(left_out));
                }
            }
        }
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        let from_there = |by: &String| made_for_another && abroad(by) == ctx.session_id;
        let own = alarms::made_here(&self.store, &task, ctx)
            || task.created_by_session.as_ref().is_some_and(from_there);
        if !own {
            task.title = ouro_core::redact::hide_link_keys(&task.title);
            task.prompt = ouro_core::redact::hide_link_keys(&task.prompt);
            // A watch's holds its pattern.
            task.schedule = ouro_core::redact::hide_link_keys(&task.schedule);
            for lines in unsent.values_mut() {
                *lines = ouro_core::redact::hide_link_keys_in(lines);
            }
        }
        let mut payload = json!({
            "cancelled": true,
            "task": task,
        });
        if let Err(e) = noted {
            payload["warning"] = json!(format!(
                "If it waits for a yes, that question stays open: {e}"
            ));
        }
        if hand_off::of(&self.store, id).is_some() {
            payload["job"] = json!(
                "Any command it was running has been told to end. What was done before that \
                 stays, and one it left in the background still runs."
            );
        } else if let Some(job) = job {
            payload["job"] = json!(job);
        } else if let Some(copies) = copies {
            // The same answer as when that machine is asked, before its note brings the task here.
            let mut others = copies.others().into_iter();
            if let Some(on) = others.find(|o| task.machine_id.as_ref() == Some(&o.machine)) {
                payload["machine"] = json!(on.name);
            }
        }
        let hidden = |shown: &Value| shown.to_string().contains(ouro_core::redact::LINK_KEY);
        let line_hidden = unsent.values().any(hidden);
        if line_hidden && !runs_here {
            payload["hidden"] = json!(WHOLE_LINES);
        } else if line_hidden || hidden(&payload["task"]) {
            payload["hidden"] = json!(WHOLE_TASK);
        }
        for (key, lines) in unsent {
            payload[key] = lines;
        }
        Ok(self.scrub(&payload))
    }

    /// A built-in habit (one with no file of its own, such as the AX review or friends' reflect
    /// habits) is written out to `habits/<id>.md` the first time the agent tunes it, so the
    /// change is the agent's to keep. Prepare the text without writing until validation passes.
    fn builtin_habit_text(&self, id: &str) -> Option<String> {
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
        Some(format!("---\n{head}---\n{body}"))
    }

    fn tune_habit(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let input = &call.input;
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`tune_habit` changes the agent's own habits, so it needs Family trust; this turn has {}",
                ctx.trust.as_str()
            ));
        }
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        let root = self
            .bundle_root
            .as_ref()
            .ok_or_else(|| "this runtime has no bundle to edit habits in".to_string())?;
        let path = root.join("habits").join(format!("{id}.md"));
        let made_for_another = ctx.action_key.as_deref() == Some(call.id.as_str());
        let mut changes: Vec<(&str, String)> = Vec::new();
        for key in ["cadence", "after_activity", "status", "machine"] {
            let Some(v) = input.get(key) else { continue };
            let v = v
                .as_str()
                .ok_or_else(|| format!("`{key}` must be a string"))?
                .trim();
            // Some models fill every field, so a blank one changes nothing.
            let v = match (key, v) {
                (_, "") => continue,
                ("cadence" | "after_activity" | "machine", "none") => String::new(),
                (_, v) => v.to_string(),
            };
            if v.contains(['\n', '\r']) {
                return Err(format!("`{key}` must fit on one line"));
            }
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
                "status" if !matches!(&*v, "active" | "paused" | "cancelled") => {
                    return Err(format!(
                        "`status` is `active`, `paused` or `cancelled`, not `{v}`"
                    ));
                }
                "machine" if !v.is_empty() => {
                    let (known, unread) = self.machines();
                    if home_name(&v, &known).is_none() {
                        if let Some(why) = unread {
                            return Err(format!(
                                "can't tell whether `machine` `{v}` is one of the machines you run on, \
                                 because their notes can't be read here ({why}). Nothing was changed; \
                                 `ouro-v2 doctor` says more on its `copies` line"
                            ));
                        }
                        let names: Vec<&str> = known.iter().map(|(_, name)| &**name).collect();
                        return Err(format!(
                            "`machine` `{v}` is none of the machines you run on: {}",
                            names.join(", ")
                        ));
                    }
                }
                _ => {}
            }
            changes.push((key, v));
        }
        let pause = habit_pause::changes(input, (!made_for_another).then(|| self.clock.now_ms()))?;
        changes.extend(pause.iter().cloned());
        if changes.is_empty() {
            return Err(
                "pass at least one of `cadence`, `after_activity`, `status` or `machine`; `none` drops \
                 any but `status`"
                    .into(),
            );
        }
        let _habit_write = self
            .habit_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read habits/{id}.md: {e}")),
        };
        let builtin = before
            .is_none()
            .then(|| self.builtin_habit_text(id))
            .flatten();
        let original = before.as_ref().or(builtin.as_ref()).ok_or_else(|| {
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
        let requested_status = changes
            .iter()
            .find(|(key, _)| *key == "status")
            .map(|(_, status)| status.clone());
        let mut status_revision_to_send = None;
        if requested_status.is_some() {
            let synced = sync_bundle_habits_dir(root, &self.store).map_err(|e| e.to_string())?;
            if synced.inserted + synced.updated > 0
                && let Some(hook) = &self.on_arc_write
            {
                hook();
            }
            let current_status = self
                .store
                .get_record(KIND_HABITS, id)
                .map_err(|e| e.to_string())?
                .as_ref()
                .map(|rec| extract_habit_status(&rec.body).to_string())
                .unwrap_or_else(|| "active".into());
            if habit_cancelled(&current_status) && requested_status.as_deref() != Some("cancelled")
            {
                return Err(format!(
                    "habit `{id}` is cancelled and cannot be resumed; create a new habit instead"
                ));
            }
            let current_revision = habit_status_revision(original);
            if current_revision.is_some_and(|revision| status_revision_parts(revision).is_none()) {
                return Err(format!(
                    "habits/{id}.md has an invalid `{HABIT_STATUS_REVISION}`; remove that frontmatter field and retry"
                ));
            }
            let revision = if made_for_another {
                let revision = input
                    .get(HABIT_STATUS_REVISION)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|revision| !revision.is_empty())
                    .ok_or_else(|| {
                        format!("forwarded habit status is missing `{HABIT_STATUS_REVISION}`")
                    })?;
                if status_revision_parts(revision).is_none() {
                    return Err(format!(
                        "forwarded habit status has an invalid `{HABIT_STATUS_REVISION}`"
                    ));
                }
                let newly_cancelled = requested_status.as_deref() == Some("cancelled")
                    && !current_status.eq_ignore_ascii_case("cancelled");
                if !newly_cancelled && !status_revision_is_newer(revision, current_revision) {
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
                            format!(
                                "habits/{id}.md no longer syncs as a habit; check its frontmatter"
                            )
                        })?;
                    if requested_status.as_deref() == Some("paused") {
                        let fm = &rec.body["frontmatter"];
                        if current_revision != Some(revision)
                            || pause
                                .iter()
                                .any(|(key, value)| text(fm, key).unwrap_or_default() != value)
                        {
                            return Err(format!(
                                "habit `{id}` has a different pause; check `list_scheduled_tasks`"
                            ));
                        }
                    }
                    let due = self.store.habit_due(&rec, now_ms);
                    let next = match (extract_habit_status(&rec.body), due.next_ms) {
                        (status, _) if habit_cancelled(status) => {
                            "cancelled: it will not run again; create a new habit to replace it"
                                .into()
                        }
                        ("paused", _) => {
                            "paused: it runs only with run_habit_now until you set status active"
                                .into()
                        }
                        (_, Some(at)) => format_iso8601_utc(at.max(now_ms)),
                        (_, None) if due.after_activity_ms.is_some() => {
                            "after the next conversation settles".into()
                        }
                        (_, None) => {
                            "never on its own: it has no cadence or after_activity".to_string()
                        }
                    };
                    return Ok(json!({
                        "id": id,
                        "changed": [],
                        "rhythm": due.rhythm(),
                        "status": extract_habit_status(&rec.body),
                        "next_run": next,
                        "also_on": [],
                        (HABIT_STATUS_REVISION): current_revision,
                    })
                    .to_string());
                }
                revision.to_string()
            } else {
                next_status_revision(current_revision, self.clock.now_ms())?
            };
            changes.push((HABIT_STATUS_REVISION, revision.clone()));
            status_revision_to_send = Some(revision);
        }
        let updated = set_frontmatter(original, &changes)
            .ok_or_else(|| format!("habits/{id}.md has no `---` frontmatter to change"))?;
        std::fs::create_dir_all(root.join("habits"))
            .map_err(|e| format!("cannot create habits/: {e}"))?;
        habit_pause::save(
            &self.store,
            ctx.starting_session(),
            made_for_another,
            id,
            &path,
            before.as_deref(),
            &updated,
        )?;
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
        let status = extract_habit_status(&rec.body);
        let next = match (status, due.next_ms) {
            (status, _) if habit_cancelled(status) => {
                "cancelled: it will not run again; create a new habit to replace it".into()
            }
            ("paused", _) => match rec.body["frontmatter"]["pause_until"].as_str() {
                Some("permanent") => "paused for good: no reminder".into(),
                Some(until) if rec.body["frontmatter"]["review_at"].is_string() => format!(
                    "paused: I'll ask once when {until} closes or at {}, whichever comes first. Only `status: active` resumes it.",
                    rec.body["frontmatter"]["review_at"]
                        .as_str()
                        .unwrap_or_default()
                ),
                Some(until) => format!(
                    "paused: I'll ask once at the end ({until}). Only `status: active` resumes it."
                ),
                None => "paused without a recorded end: I'll ask once whether to resume it".into(),
            },
            (_, Some(at)) => format_iso8601_utc(at.max(now_ms)),
            (_, None) if due.after_activity_ms.is_some() => {
                "after the next conversation settles".into()
            }
            (_, None) => "never on its own: it has no cadence or after_activity".to_string(),
        };
        let mut result = json!({
            "id": id,
            "changed": changes
                .iter()
                .filter(|(key, _)| *key != HABIT_STATUS_REVISION && text(input, key).is_some())
                .map(|(k, v)| json!({*k: v}))
                .collect::<Vec<_>>(),
            "rhythm": due.rhythm(),
            "status": status,
            "next_run": next,
            "also_on": [],
        });
        if changes.iter().any(|(k, _)| *k == "cadence")
            && status == "active"
            && due.after_activity_ms.is_none()
        {
            match due.cadence.as_deref().map(ScheduleExpr::parse) {
                Some(Ok(ScheduleExpr::Interval { .. })) => {
                    result["cadence"] = soonest("the wait for the next starts when a run ends");
                }
                Some(Ok(ScheduleExpr::Cron(_))) => {
                    result["cadence"] = soonest("a time that comes during a run is skipped");
                }
                _ => {}
            }
        }
        drop(_habit_write);
        habit_pause::describe(
            &rec.body,
            &mut result,
            text(input, "pause_reason").is_some(),
        );
        if made_for_another {
            result[HABIT_STATUS_REVISION] = rec.body["frontmatter"][HABIT_STATUS_REVISION].clone();
        } else if let Some(status) = requested_status
            && let Some(revision) = status_revision_to_send
            && let Some(copies) = others(&self.copies, &call.id, ctx)
        {
            let mut update = json!({"id": id, "status": status, (HABIT_STATUS_REVISION): revision});
            for (key, value) in pause {
                if !value.is_empty() {
                    update[key] = value.into();
                }
            }
            result["also_on"] = json!(copies.tune_habit_on_others(
                ctx.starting_session(),
                &update,
                ctx.trust,
                cancel
            )?);
        }
        Ok(self.scrub(&result))
    }

    /// A local `ouro event submit` adapter can still feed the watch without a relay.
    fn report_source(&self, pattern: &str, payload: &mut Value) {
        Self::report_source_with(pattern, payload, |source, repository| {
            self.event_relay
                .as_ref()
                .map(|r| crate::senses::events::coverage(r, &self.store, source, repository))
        });
    }

    fn report_source_with(
        pattern: &str,
        payload: &mut Value,
        check: impl FnOnce(&str, Option<String>) -> Option<Result<Coverage, &'static str>>,
    ) {
        let Some((source, repository)) = crate::senses::events::relay_source(pattern) else {
            return;
        };
        let reason = match check(source, repository) {
            Some(Ok(Coverage::Ready)) => return,
            Some(Ok(Coverage::UnknownRepositories)) => {
                if let Value::String(note) = &mut payload["note"] {
                    note.push_str(" The relay accepts GitHub events for this agent, but this check doesn't say which repositories send them. If you need certainty, poll the repository directly with `shell` and `wake_on: line`.");
                }
                return;
            }
            Some(Ok(Coverage::MissingRepository(name))) => format!(
                "The relay doesn't list `{name}` for this agent. This watch won't fire on relayed GitHub events from `{name}`."
            ),
            Some(Err(why)) => format!("I couldn't verify `{source}` for this agent: {why}."),
            Some(Ok(Coverage::MissingSource)) => format!(
                "The relay doesn't accept `{source}` for this agent. This watch won't fire on relayed `{source}` events."
            ),
            None => format!(
                "This agent has no event relay. This watch won't fire on relayed `{source}` events."
            ),
        };
        let mut warning = format!(
            "{reason} Use `shell` with `wake_on: line` and a `match` regex. Poll the source directly, not the events log, and print a matching line only for the changes you need."
        );
        if source == "github" && !pattern.contains('|') {
            if pattern.ends_with(" pull_request closed")
                || pattern.ends_with(" pull_request closed merged")
            {
                let state = if pattern.ends_with(" merged") {
                    "^MERGED$"
                } else {
                    "^(CLOSED|MERGED)$"
                };
                warning.push_str(&format!(" For one PR, poll `gh pr view NUMBER -R OWNER/REPO --json state --jq .state` with a sleep between checks and `match: {state}`."));
            } else if pattern.contains(" issue_comment") {
                warning.push_str(" To catch edits, compare `updated_at` for existing comment IDs as well as looking for new ones.");
            }
        }
        payload["warning"] = json!(warning);
    }

    fn run_habit_now(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("run_habit_now")?;
        let id =
            text(input, "id").ok_or_else(|| "`id` (non-empty string) is required".to_string())?;
        if ctx.session_id == format!("habit:{id}") || ctx.subagent_depth >= 2 {
            return Err(format!(
                "refusing recursive trigger of habit `{id}` from session `{}`",
                ctx.session_id
            ));
        }
        // Habit files are read before a turn, so what this turn wrote in one isn't known yet.
        if let Some(root) = &self.bundle_root {
            let read = sync_bundle_habits_dir(root, &self.store).map_err(|e| e.to_string())?;
            if read.inserted + read.updated > 0
                && let Some(hook) = &self.on_arc_write
            {
                hook();
            }
        }
        // A habit runs with the trust it declares (Family by default) and its summary comes back
        // to this turn, so a turn may only trigger one that runs with no more trust than it has.
        if let Some(rec) = self
            .store
            .get_record(KIND_HABITS, id)
            .map_err(|e| e.to_string())?
        {
            let habit_trust = manual_habit_trust(&rec)?;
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
        let mut payload = json!({
            "ran": true,
            "habit_id": outcome.habit_id,
            "status": outcome.status,
            "steps": outcome.steps,
            "summary": outcome.summary,
            "receipt": outcome.receipt,
        });
        // The habit ran in a session of its own.
        let shown = ouro_core::redact::hide_link_keys_in(&payload);
        if shown != payload {
            payload = shown;
            payload["hidden"] = json!(match ctx.trust.is_guest() {
                true =>
                    "A link's key lets anyone in, so it reads [REDACTED:link-key] here. Only a \
                         Family turn can read it whole.",
                false => WHOLE_HABIT,
            });
        }
        Ok(self.scrub(&payload))
    }
}

impl ToolExecutor for ScheduleTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut hand_off = json!({
            "type": "object",
            "properties": {
                "job": {"type": "string", "description": "The whole job, for someone who hasn't read this chat, with the files, links and facts it needs. Write a limit as what mustn't happen, such as new spending, never as a stop to ask because a site may want a sign-in."},
                "done_when": {"type": "string", "description": "What is true when it is done."},
                "words": {"type": "string", "description": "What the person wrote, letter for letter, with anything they agreed to since. Give it with `say` too when they wrote something new: whoever tries the finished work knows only this."},
                "part_of": {"type": "string", "description": "Always give it with job: the open card or bigger ask of theirs this helps finish, as `track/slug` and which part, or else where you looked."},
                "answer_to": {"type": "object", "description": "Your turn context's `reply_to` as it is, if it has one.", "required": ["sense", "conversation_id"], "properties": {"sense": {"type": "string"}, "conversation_id": {"type": "string"}, "in_reply_to": {"type": "string"}}},
                "by": {"type": "string", "description": "When they want it, if they said."},
                "tries": {"type": "integer", "minimum": 1, "description": "Copies doing the same job side by side, each its own way."},
                "id": {"type": "string", "description": "The job. `list_scheduled_tasks` shows what it asks, and in `stands_still` the words that hold it; wrote has whole what a reply hid."},
                "say": {"type": "string", "description": "Pass on a person's answer in their words."},
                "ask": {"type": "string", "description": "Inside a job: the one question it can't go on without. End your turn after it."}
            }
        });
        // Said only where one is set up: every chat carries this before anyone's first word, and
        // `to` can't work without one. What `to` is told without one says how to add it.
        let to = coding_tools::names(self.bundle_root.as_deref()).join(", ");
        if !to.is_empty() {
            hand_off["properties"]["to"] = json!({"type": "string", "description": format!("A coding tool to do the job instead of you ({to}). Needs Family trust and cwd.")});
            hand_off["properties"]["cwd"] = json!({"type": "string", "description": "With to: the full path of an existing folder it works in. Put what it needs from the plan in job: a coding tool can't look it up."});
        }
        vec![
            ToolDescriptor::new(
                "schedule_task",
                "Wake with a model turn later, on repeat or on an event when each wake needs judgement. To check, filter or route, use a `shell` wake_on: line script (a flight: `ouro-v2 flight XY123 2027-03-04`); a turn only when it prints. Needs title, prompt and one of run_at, in_minutes, every_minutes, cron (UTC unless time_zone says) or on_event. Needs Friend, Own or Family trust; on_event needs Own or Family trust. Watches hear only events sent to you: read warning or note. Set once in a handed-off job with no target chat, it only wakes that job. Hold a message only when asked: one-shot at the time given.",
                json!({
                    "type": "object",
                    "required": ["title", "prompt"],
                    "properties": {
                        "title": {"type": "string", "description": "Short human-readable title for the reminder or scheduled task."},
                        "prompt": {"type": "string", "description": "What to do when it wakes. This text stays as you write it now, so name a card (`track/slug`) or file instead of copying its state or asks: a card you name is shown as it reads then, if that is news."},
                        "run_at": {"type": "string", "description": "One-shot ISO-8601 UTC timestamp (for example `2026-12-10T17:00:00Z`)."},
                        "in_minutes": {"type": "integer", "minimum": 1, "description": "One-shot delay in minutes from the current time."},
                        "every_minutes": {"type": "integer", "minimum": 1, "description": "Recurring interval in minutes, the soonest it runs: a run that takes longer holds up the next. Every tick is a model turn, even when nothing changed: to look for a change, loop in a `shell` wake_on: line script instead."},
                        "cron": {"type": "string", "description": "Recurring 5-field UTC cron expression (`min hour dom month dow`, for example `0 9 * * 1-5`). Every tick is a model turn, as with every_minutes."},
                        "time_zone": {"type": "string", "description": "Optional: read `run_at` and `cron` as local time here: an IANA zone (`Europe/London`) or a friend's id or name for their time (\"9am Sam's time\" is `run_at: \"9am\", time_zone: \"Sam\"`). `run_at` is then `HH:MM` or `9am` (next occurrence) or `2026-12-21T09:00`."},
                        "target_sense": {"type": "string", "description": "Optional: where to report, as a connected sense id (for example `teams`, `imessage`, `mail`) paired with `target_conversation_id`."},
                        "target_conversation_id": {"type": "string", "description": "Optional destination conversation, chat, or peer id paired with `target_sense`."},
                        "on_event": {"type": "string", "description": "Wake with a model turn on each event that matches this regex, for events that each need a decision. To filter further or pass events on, have a `shell` wake_on: line script follow the same lines (`tail -n0 -F state/events/events.log`) and print only what needs you. Each event is one line, `<source> <subject> <what happened>`: `github ourostack/ouroboros#2857 check_suite completed success`, `github ourostack/ouroboros#2857 pull_request closed merged`, `appstore Anyhoo appStoreVersionAppVersionStateUpdated IN_REVIEW -> READY_FOR_DISTRIBUTION`, `tailscale aris-mac-mini online`, `a2a Ouroboros dark aris-mac-mini` (an A2A peer stopped answering), `a2a Ouroboros link-broken aris-mac-mini` (it runs, but this machine can't reach it), `a2a Ouroboros program-gone aris-mac-mini` (its `ouro-v2` file is gone there) or `program-back` (the file is there again, the agent isn't; you are woken for all four anyway). An event this machine heard late, as after sleep, ends in `(late, from <time>)`; your regex isn't matched against that, and events from before you set this don't wake you. Wakes once unless max_wakes says more; expires_in_minutes defaults to a day, and you hear if nothing matched by then."},
                        "max_wakes": {"type": "integer", "minimum": 1, "description": "With on_event: how many matching events wake you before it stops (default 1)."},
                        "expires_in_minutes": {"type": "integer", "minimum": 1, "description": "With on_event: when to stop watching (default 1440)."},
                        "debounce_seconds": {"type": "integer", "minimum": 0, "description": "With on_event: gather events this close together into one wake."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Friend)
            .needing_for("a watch (`on_event`)", Trust::Own)
            .in_chat(),
            ToolDescriptor::new(
                "hand_off",
                "Move a job of more than a few minutes out of this chat, tell them you're on it and keep answering here. Noting news, or that they settled or called something off, isn't a job: do it here with `desk_record_write`. It has your tools and this turn's trust. You are woken when it ends, asks or goes quiet, so never wait for it; for a part needed before you reply, use a sub-agent. `job` with `done_when` hands one off; `id` with `say` answers one, tells it something or has an ended one go on, and `say` \"wait\" holds one until \"go on\". A job can't hand off another. `cancel_scheduled_task` stops one.",
                hand_off,
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "list_scheduled_tasks",
                "List unfinished tasks, habits and watches: next run, last result, owning `machine` and daemon pause flag. `really` flags runs too long for their rhythm. Text ending `…` is cut; `id` reads one whole. Watches show `watching` or `paused`, their listener, and `pause` with group, reason, since and review condition; legacy pauses say `no reason saved`. Another machine's watch says `ended` when over or expired, `unknown` while unreachable. `left_out` counts completed tasks.",
                json!({
                    "type": "object",
                    "properties": {
                        "include_completed": {"type": "boolean", "description": "Also list tasks that are over (completed, cancelled, failed, interrupted, ended), in brief: id, title, status, last run and machine. Default `false`."},
                        "id": {"type": "string", "description": "Show only this task or habit, whole, with its latest receipt, whether or not it is over. One that only another machine has is asked for there (`on`), which can take a few minutes; `not_whole` says why it couldn't be."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "tune_watch",
                "Tune `id` or pause/resume `ids` on their own machine; list_scheduled_tasks shows them. A group or agent-stop pause needs `pause_reason` and `pause_until`, saving time and session but excluding already-paused watches. An agent-stop's go-ahead, or a saved time/GitHub condition, asks once to review the group, people's and agents' listeners first; nothing resumes automatically. Pause stops the job and holds wakes across restarts; resume keeps place and expiry. `restart` loads a changed script, keeping id, expiry, wakes used and prompt.",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "Watch id, not the job id. Give this or `ids`."},
                        "ids": {"type":"array","minItems":1,"uniqueItems":true,"items":{"type":"string"},"description":"Watch ids to pause or resume together, instead of id. All are validated before any changes. Already-paused watches retain their own pause."},
                        "pause_reason": {"type":"string","description":"Why this group is paused, in one line. Required for a group or an agent-wide stop."},
                        "pause_until": {"type":"string","description":"`go_ahead` when a person said stop: every turn in this chat, and in all-Family chats, then shows the group until you decide it, and a review comes at `review_at`. Otherwise as for tune_habit: a future time with a zone, owner/repo#12, a GitHub URL, or permanent. Nothing resumes automatically; go-ahead reviews watches owned by an agent-wide stop even with permanent."},
                        "review_at": {"type":"string","description":"For a GitHub or `go_ahead` pause, when to look again if it has not ended. Same 12-hour default as tune_habit."},
                        "max_wakes": {"type": "integer", "minimum": 1, "description": "How many times it wakes you, those it has used included. Default 1; then the job is stopped."},
                        "expires_in_minutes": {"type": "integer", "minimum": 1, "description": "Counted from now. A new watch gets 1440."},
                        "debounce_seconds": {"type": "integer", "minimum": 0, "description": "Gather a burst into one wake."},
                        "target_sense": {"type": "string", "description": "Wake another chat."},
                        "target_conversation_id": {"type": "string"},
                        "portable": {"type": "boolean", "description": "Set true only if the command only reads a durable condition or history, can find changes since this watch was set when restarted from the top, and needs no files, directory or sign-in belonging to this machine. Give each event a stable, distinct matching line so replayed history is not new news. Another answer-capable, unpaused copy can then restart it after this copy has been silent for three minutes. Otherwise no command runs elsewhere: you wake once to decide. repeatable alone does not make a watch portable."},
                        "status": {"type": "string", "enum": ["restart", "paused", "watching"], "description": "`restart` stops the watch's command and runs the same command again from the top, so it loads a changed script. Matching lines the old copy printed that haven't woken you still do, the latest 20 of them. `paused` holds the watch; `watching` resumes it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "cancel_scheduled_task",
                "Cancel a scheduled task by id so it doesn't run again; cancelling a watch also stops its job, on whichever of your machines runs it. `unsent_lines` in the answer has matched lines (the latest 1,000, or 100 KB) no turn has had: act on them, because nothing will wake you for them. `unsent_repeats` has those an earlier run printed too, so maybe old news. `unsent_left_out` counts others, before or among these. If that machine can't be heard, the cancel is saved for it and `job` says so; cancel again later for its lines. To pause one, use tune_watch. Habit files under `habits/` are not touched.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Identifier of the scheduled task to cancel."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "declare_machine_lost",
                "Family turn only. Explicitly declare one machine permanently lost, never because it is quiet. Ends only its earlier watches and stranded turns, and lists how to start watches again. A disconnected copy can still act until it reconnects.",
                json!({"type":"object", "required":["machine"], "properties":{
                    "machine":{"type":"string","description":"Machine id or name from doctor, or `machine unknown` for a backup with no origin."}
                }}),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Family),
            ToolDescriptor::new(
                "tune_habit",
                "Change a habit's rhythm (`cadence`, `after_activity`), status or `machine` in `habits/<id>.md`. To pause, give `pause_reason` and `pause_until`. You'll be asked once at the time or GitHub closure, whichever comes first. Nothing resumes automatically. Status changes reach connected copies and name any that could not confirm. `none` drops a rhythm, and a blank one leaves it unchanged. Returns the rhythm and next run. To run one now, use `run_habit_now`. Needs Family trust.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Habit identifier (stem of `habits/<id>.md`)."},
                        "cadence": {"type": "string", "description": "How often it runs, each run a model turn: an interval (`30m`, `6h`, `1d`) or a 5-field UTC cron (`0 4 * * *`). One run at a time: an interval counts from the end of the last run, and a cron time that comes during a run is skipped. `none` drops it."},
                        "after_activity": {"type": "string", "description": "Run once people have been quiet this long after messaging you in a chat (`10m`; MCP and CLI sessions don't count), at most once per conversation. `none` drops it."},
                        "status": {"type": "string", "enum": ["active", "paused", "cancelled"], "description": "`paused` stops scheduled runs but still allows `run_habit_now`. `active` resumes a pause. `cancelled` permanently ends the habit, including manual runs. Create a new habit to replace it."},
                        "pause_reason": {"type": "string", "description": "Required with `paused`: why you stopped it, in one line."},
                        "pause_until": {"type": "string", "description": "Required with `paused`: a future time with a zone (2027-01-04T12:00:00Z), a GitHub issue or pull request (owner/repo#12 or URL, checked for closure or merge), or `permanent` for no reminder."},
                        "review_at": {"type": "string", "description": "Only for a GitHub wait: when to ask even if it is still open. A future time with a zone, default 12 hours from now. Pausing again sets a new time."},
                        "machine": {"type": "string", "description": "The machine whose files or apps it needs, by name or id. While that machine is up, only it runs the habit; once it has been quiet for 3 minutes, another copy of you does. `none` lets any copy run it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Family)
            .in_chat(),
            ToolDescriptor::new(
                "run_habit_now",
                "Run one habit (the stem of `habits/<id>.md`) now as its own turn, record a receipt in `habit_receipts` and return it. A paused habit can run this way; a cancelled one can't.",
                json!({
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string", "description": "Synced habit identifier (stem of `habits/<id>.md`, for example `morning-check`)."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing_for("a habit that sets no lower `trust`", Trust::Family)
            .needing_for("one with `trust: friend`", Trust::Own),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let result = match call.name.as_str() {
            "schedule_task" => self.schedule_task(&call.input, ctx),
            "list_scheduled_tasks" => self.list_scheduled_tasks(call, ctx, cancel),
            "tune_watch" => self.tune_watch(&call.input, ctx),
            "cancel_scheduled_task" => self.cancel_scheduled_task(call, ctx, cancel),
            "declare_machine_lost" => match (ctx.trust, text(&call.input, "machine")) {
                (Trust::Family, Some(machine)) => super::copies::loss::declare(
                    &self.store,
                    self.copies.get().map(Arc::as_ref),
                    machine,
                    self.clock.now_ms(),
                )
                .map(|answer| {
                    if let Some(hook) = &self.on_arc_write {
                        hook();
                    }
                    self.scrub(&answer)
                }),
                (Trust::Family, None) => {
                    Err("Name the permanently lost `machine` shown by doctor.".into())
                }
                _ => Err(
                    "Nothing declared: only a Family turn can declare a machine permanently lost."
                        .into(),
                ),
            },
            "run_habit_now" => self.run_habit_now(&call.input, ctx),
            "hand_off" => self.hand_off(&call.input, ctx, cancel),
            "tune_habit" => self.tune_habit(call, ctx, cancel),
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

pub(crate) const HABIT_STATUS_REVISION: &str = "_ouro_status_revision";

fn habit_status_revision(text: &str) -> Option<&str> {
    let (opening, rest) = text.split_once('\n')?;
    if opening.trim_start_matches('\u{feff}').trim_end() != "---" {
        return None;
    }
    let head = rest.split_once("\n---")?.0;
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == HABIT_STATUS_REVISION)
            .then(|| value.trim().trim_matches(|c| c == '"' || c == '\''))
    })
}

fn status_revision_parts(revision: &str) -> Option<(u64, &str)> {
    let (counter, event) = revision.split_once(':')?;
    if counter.len() != 20
        || !counter.bytes().all(|byte| byte.is_ascii_digit())
        || event.len() != 16
        || !event.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((counter.parse().ok()?, event))
}

fn status_revision_is_newer(candidate: &str, current: Option<&str>) -> bool {
    let Some(candidate) = status_revision_parts(candidate) else {
        return false;
    };
    current
        .and_then(status_revision_parts)
        .is_none_or(|current| candidate > current)
}

fn next_status_revision(current: Option<&str>, now_ms: u64) -> Result<String, String> {
    let next = match current {
        Some(current) => status_revision_parts(current)
            .ok_or_else(|| format!("invalid `{HABIT_STATUS_REVISION}`"))?
            .0
            .checked_add(1)
            .ok_or_else(|| format!("`{HABIT_STATUS_REVISION}` is exhausted"))?,
        None => 0,
    };
    Ok(format!(
        "{:020}:{}",
        now_ms.max(next),
        random_hex(&OsRng, 8)
    ))
}

/// `text` with each `key: value` in `changes` set in its leading `---` frontmatter: replaced
/// where the key is, added where it isn't, removed when the value is empty. `None` without
/// frontmatter.
fn set_frontmatter(text: &str, changes: &[(&str, String)]) -> Option<String> {
    let (head, rest) = text.split_once('\n')?;
    if head.trim_start_matches('\u{feff}').trim_end() != "---" {
        return None;
    }
    let newline = if head.ends_with('\r') { "\r\n" } else { "\n" };
    let end = rest.find(&format!("{newline}---"))?;
    let (fm, tail) = rest.split_at(end);
    let mut lines: Vec<String> = fm.lines().map(str::to_string).collect();
    for (key, value) in changes {
        let matches = |l: &String| l.split_once(':').is_some_and(|(k, _)| k.trim() == *key);
        let at = lines.iter().position(matches).unwrap_or(lines.len());
        lines.retain(|l| !matches(l));
        if !value.is_empty() {
            let line = if *key == "pause_reason" {
                format!("{key}: {}", json!(value))
            } else {
                format!("{key}: {value}")
            };
            lines.insert(at, line);
        }
    }
    Some(format!("{head}\n{}{tail}", lines.join(newline)))
}

#[cfg(test)]
mod source_warning_tests {
    use super::*;

    #[test]
    fn setup_warns_only_about_the_named_relay_source_and_distinguishes_unknown() {
        for pattern in [
            "^a2a ",
            "^tailscale host online",
            "pull_request closed",
            "github-actions",
            "desk online",
            "^github x|^desk y",
        ] {
            let mut reply = json!({});
            ScheduleTools::report_source_with(pattern, &mut reply, |_, _| {
                panic!("unexpected relay check for {pattern}")
            });
            assert!(reply.get("warning").is_none(), "{reply}");
        }
        for (pattern, source) in [
            (r"(?i)^github.*#(42|43)\b.*closed", "github"),
            (r"(?i)^desk\s+news", "desk"),
        ] {
            let mut reply = json!({});
            ScheduleTools::report_source_with(pattern, &mut reply, |asked, _| {
                assert_eq!(asked, source);
                Some(Ok(Coverage::MissingSource))
            });
            let warning = reply["warning"].as_str().unwrap();
            for part in [source, "won't fire", "`shell`", "wake_on: line"] {
                assert!(warning.contains(part), "{warning}");
            }
            assert!(!warning.contains("couldn't verify"), "{warning}");
        }
        for pattern in ["^github ping", "(?i)^AppStore Example", "^desk news"] {
            let mut reply = json!({});
            ScheduleTools::report_source_with(pattern, &mut reply, |_, _| {
                Some(Err("the relay check failed"))
            });
            let warning = reply["warning"].as_str().unwrap();
            assert!(
                warning.contains("couldn't verify") && warning.contains("wake_on: line"),
                "{warning}"
            );
            assert!(!warning.contains("won't fire"), "{warning}");
        }
    }

    #[test]
    fn setup_names_a_repository_the_relay_does_not_list_and_says_when_it_cannot_tell() {
        for pattern in [
            r"(?i)^github example/project#(7|8) issue_comment",
            r"github example/project@main push",
            r"^github\s+example/project#42\s+pull_request closed",
            r"^github(\s+)example/project#43",
        ] {
            let ask = |answer: fn(String) -> Coverage| {
                let mut reply = json!({"note": "Watching."});
                ScheduleTools::report_source_with(pattern, &mut reply, |source, repository| {
                    assert_eq!(source, "github");
                    Some(Ok(answer(repository.expect(pattern))))
                });
                reply
            };
            let reply = ask(Coverage::MissingRepository);
            let warning = reply["warning"].as_str().unwrap();
            for part in [
                "example/project",
                "won't fire",
                "relayed",
                "`shell`",
                "wake_on: line",
            ] {
                assert!(warning.contains(part), "{warning}");
            }
            assert_eq!(reply["note"], "Watching.");

            let reply = ask(|_| Coverage::UnknownRepositories);
            assert!(reply.get("warning").is_none(), "{reply}");
            let note = reply["note"].as_str().unwrap();
            assert!(note.contains("doesn't say which repositories"), "{note}");
        }
    }

    #[test]
    fn a_pattern_covering_multiple_repositories_names_none_to_the_relay() {
        for pattern in [
            "^github example/project#7|^github example/other#8",
            "^github example/project.*#7",
            "^github example/project",
            r"^github example/project\s*.*",
            r"^github(\s+)example/project#7|^github(\s+)example/other#7",
        ] {
            let mut reply = json!({"note": "Watching."});
            ScheduleTools::report_source_with(pattern, &mut reply, |source, repository| {
                assert_eq!((source, repository), ("github", None), "{pattern}");
                Some(Ok(Coverage::UnknownRepositories))
            });
            assert!(reply.get("warning").is_none(), "{reply}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_owner_lookup_does_not_claim_separate_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let task = store.wake_task(
            "task-check".into(),
            "Check CI".into(),
            "Check the result.".into(),
            "family",
            0,
        );
        store.create_local_task(&task, None).unwrap();
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute_batch("DROP TABLE arc_records")
            .unwrap();
        let wakes = hand_off::wakes(&store, &task);
        assert!(wakes.starts_with("unknown:"), "{wakes}");
        assert!(wakes.contains("arc_records"), "{wakes}");
        assert!(wakes.contains("list_scheduled_tasks"), "{wakes}");
        assert!(!wakes.contains("a turn of its own"), "{wakes}");
    }

    #[test]
    fn habit_status_changes_replace_duplicate_fields() {
        let file = "---\nstatus: active\ncadence: 1h\nstatus: active\n---\nWork.\n";
        assert_eq!(
            set_frontmatter(file, &[("status", "cancelled".into())]).unwrap(),
            "---\nstatus: cancelled\ncadence: 1h\n---\nWork.\n"
        );
        assert_eq!(
            set_frontmatter(file, &[("status", String::new())]).unwrap(),
            "---\ncadence: 1h\n---\nWork.\n"
        );
    }

    #[test]
    fn habit_status_revisions_are_ordered_and_checked() {
        let earlier = format!("{:020}:{}", 42, "a".repeat(16));
        let later = format!("{:020}:{}", 42, "b".repeat(16));
        assert!(status_revision_is_newer(&later, Some(&earlier)));
        assert!(!status_revision_is_newer(&earlier, Some(&later)));
        assert!(!status_revision_is_newer("bad", Some(&earlier)));
        assert!(status_revision_parts("42:not-a-valid-event").is_none());

        let next = next_status_revision(Some(&earlier), 1).unwrap();
        assert_eq!(status_revision_parts(&next).unwrap().0, 43);
        assert!(next_status_revision(Some("bad"), 1).is_err());
        assert!(
            next_status_revision(
                Some(&format!("{:020}:{}", u64::MAX, "a".repeat(16))),
                u64::MAX
            )
            .is_err()
        );
    }

    #[test]
    fn habit_status_revision_is_read_from_frontmatter() {
        let revision = format!("{:020}:{}", 42, "a".repeat(16));
        let file = format!("---\nstatus: paused\n{HABIT_STATUS_REVISION}: \"{revision}\"\n---\n");
        assert_eq!(habit_status_revision(&file), Some(revision.as_str()));
        assert_eq!(habit_status_revision("no frontmatter"), None);
    }
}
