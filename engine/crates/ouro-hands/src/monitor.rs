//! `shell` with `wake_on`: a background job the daemon watches with no model turn, waking the
//! agent when the job exits or a line of its output matches. The job is an ordinary background
//! job ([`crate::jobs::JobManager`]), so it survives daemon restarts. The wake is a one-shot
//! scheduled task, kept in status [`TASK_WATCHING`] until the monitor fires, with the
//! [`JobMonitor`] beside it under the task's id. So `list_scheduled_tasks` shows it,
//! `cancel_scheduled_task` stops it, and a wake reaches a chat, waits out a busy turn and leaves
//! a receipt as any scheduled task does. The daemon's scheduler reads the job and fires the wake.
//!
//! `schedule_task` with `on_event` makes the same monitor with no job: it reads the events log
//! ([`ouro_arc::events_log_path`]) from the end, and wakes when an event's line matches.

use crate::alarms::Names;
use ouro_arc::{
    ArcStore, JobMonitor, KIND_JOB_MONITORS, MadeFor, ScheduledTask, TASK_WATCHING, WakeOn,
    format_iso8601_utc,
};
use ouro_core::{OsRng, ToolContext, given, random_hex};
use serde_json::{Value, json};

const DEFAULT_EXPIRES_MINUTES: u64 = 24 * 60;

/// What a job's watch set without a prompt tells the agent.
pub(crate) const JOB_WOKE: &str = "Your background job woke you. Act on what it found.";

/// What `shell`'s `wake_on`, or `schedule_task`'s `on_event`, asks for.
pub struct Request {
    wake_on: WakeOn,
    pattern: Option<String>,
    prompt: String,
    expires_ms: u64,
    max_wakes: u32,
    debounce_ms: u64,
    target: Option<(String, String)>,
    title: Option<String>,
    portable: bool,
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn number(input: &Value, key: &str, min: u64) -> Result<Option<u64>, String> {
    let value = if min == 0 {
        input.get(key)
    } else {
        given(input, key)
    };
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n >= min)
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a whole number, {min} or more")),
    }
}

/// What a watch is set to. `shell` and `schedule_task` take these when it is set, and `tune_watch`
/// changes them afterwards.
#[derive(Default, PartialEq)]
pub struct Settings {
    expires_ms: Option<u64>,
    max_wakes: Option<u32>,
    debounce_ms: Option<u64>,
    target: Option<(String, String)>,
    portable: Option<bool>,
}

impl Settings {
    /// Those `input` gives.
    pub fn parse(input: &Value) -> Result<Self, String> {
        let target = match (
            text(input, "target_sense"),
            text(input, "target_conversation_id"),
        ) {
            (Some(s), Some(c)) => Some((s.to_string(), c.to_string())),
            (None, None) => None,
            _ => {
                return Err("`target_sense` and `target_conversation_id` go together".into());
            }
        };
        let portable = match input.get("portable") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(portable)) => Some(*portable),
            Some(_) => return Err("`portable` must be true or false".into()),
        };
        Ok(Self {
            expires_ms: number(input, "expires_in_minutes", 1)?.map(|n| n.saturating_mul(60_000)),
            max_wakes: number(input, "max_wakes", 1)?.map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
            debounce_ms: number(input, "debounce_seconds", 0)?.map(|n| n.saturating_mul(1_000)),
            target,
            portable,
        })
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Changes a watch and its task to these. `waking` is whether a wake of it is on its way now.
    pub fn apply(
        self,
        task: &mut ScheduledTask,
        watch: &mut JobMonitor,
        waking: bool,
        now_ms: u64,
    ) -> Result<(), String> {
        if let Some(n) = self.max_wakes {
            if n <= watch.wakes {
                return Err(format!(
                    "it has used {} of its wakes, and `max_wakes` counts those too: give {} or \
                     more, or stop it with cancel_scheduled_task",
                    watch.wakes,
                    watch.wakes.saturating_add(1)
                ));
            }
            watch.max_wakes = n;
        }
        if self.target.is_some() && waking {
            return Err(
                "it is waking a chat now, so which chat it wakes can change after this wake's turn: give \
                 the other settings now, and if no later turn can do it, cancel this watch and set \
                 one for that chat"
                    .into(),
            );
        }
        if let Some((sense, conversation)) = self.target {
            task.target_sense = Some(sense);
            task.target_conversation_id = Some(conversation);
        }
        watch.portable = self.portable.unwrap_or(watch.portable);
        watch.debounce_ms = self.debounce_ms.unwrap_or(watch.debounce_ms);
        if let Some(ms) = self.expires_ms {
            watch.expires_at_ms = now_ms.saturating_add(ms);
        }
        Ok(())
    }
}

/// How to change what a new watch is set to, for the reply that sets it.
fn how_to_change(id: &str, event: bool) -> String {
    let portable = if event {
        ""
    } else {
        ", or portable, which lets another of your machines run it if this one goes quiet"
    };
    format!(
        "To change that, call tune_watch {{\"id\":\"{id}\",\"expires_in_minutes\":<from now>}}; it \
         also takes max_wakes, debounce_seconds, target_sense with target_conversation_id{portable}."
    )
}

impl Request {
    /// The monitor `input` asks for, or `None` without `wake_on`.
    pub(crate) fn parse(input: &Value) -> Result<Option<Self>, String> {
        let wake_on = match text(input, "wake_on") {
            None => return Ok(None),
            Some("exit") => WakeOn::Exit,
            Some("line") => WakeOn::Line,
            Some(other) => return Err(format!("`wake_on` is `exit` or `line`, not `{other}`")),
        };
        let pattern = text(input, "match").map(str::to_string);
        match (wake_on, &pattern) {
            (WakeOn::Line, None) => {
                return Err("`wake_on: line` needs `match`, a regex a line must match".into());
            }
            (WakeOn::Line, Some(p)) => {
                regex::Regex::new(p).map_err(|e| format!("`match` is not a regex: {e}"))?;
            }
            (WakeOn::Exit, Some(_)) => {
                return Err("`match` goes with `wake_on: line`; `exit` wakes on any exit".into());
            }
            _ => {}
        }
        Self::finish(input, wake_on, pattern, JOB_WOKE).map(Some)
    }

    /// The event monitor `schedule_task`'s `input` asks for, or `None` without `on_event`.
    pub fn parse_event(input: &Value) -> Result<Option<Self>, String> {
        let Some(pattern) = text(input, "on_event") else {
            return Ok(None);
        };
        regex::Regex::new(pattern).map_err(|e| format!("`on_event` is not a regex: {e}"))?;
        let mut request = Self::finish(
            input,
            WakeOn::Event,
            Some(pattern.to_string()),
            "An event you watch for happened. Act on it.",
        )?;
        request.title = text(input, "title").map(str::to_string);
        Ok(Some(request))
    }

    fn finish(
        input: &Value,
        wake_on: WakeOn,
        pattern: Option<String>,
        default_prompt: &str,
    ) -> Result<Self, String> {
        let set = Settings::parse(input)?;
        Ok(Self {
            wake_on,
            pattern,
            prompt: text(input, "prompt").unwrap_or(default_prompt).to_string(),
            expires_ms: set.expires_ms.unwrap_or(DEFAULT_EXPIRES_MINUTES * 60_000),
            max_wakes: set.max_wakes.unwrap_or(1),
            debounce_ms: set.debounce_ms.unwrap_or(0),
            target: set.target,
            title: None,
            portable: set.portable.unwrap_or(false),
        })
    }

    /// Keeps the wake for job `job_id` (running `command` in `cwd`) as a watching scheduled task
    /// and its monitor, together or not at all, and returns what the agent is told. `made_for` is
    /// who the turn runs for.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        self,
        store: &ArcStore,
        ctx: &ToolContext,
        names: &Names<'_>,
        now_ms: u64,
        job_id: &str,
        command: &str,
        cwd: &str,
        made_for: Option<MadeFor>,
    ) -> Result<Value, String> {
        self.keep(store, ctx, names, now_ms, job_id, command, cwd, 0, made_for)
    }

    /// Keeps an event monitor that reads the events log on from `offset`, its end now, for the
    /// person `made_for`.
    pub fn register_event(
        self,
        store: &ArcStore,
        ctx: &ToolContext,
        names: &Names<'_>,
        now_ms: u64,
        offset: u64,
        made_for: Option<MadeFor>,
    ) -> Result<Value, String> {
        self.keep(store, ctx, names, now_ms, "", "", "", offset, made_for)
    }

    #[allow(clippy::too_many_arguments)]
    fn keep(
        self,
        store: &ArcStore,
        ctx: &ToolContext,
        names: &Names<'_>,
        now_ms: u64,
        job_id: &str,
        command: &str,
        cwd: &str,
        offset: u64,
        made_for: Option<MadeFor>,
    ) -> Result<Value, String> {
        let id = format!("watch-{now_ms}-{}", random_hex(&OsRng, 4));
        let expires_at_ms = now_ms.saturating_add(self.expires_ms);
        let until = match (&self.wake_on, &self.pattern) {
            (WakeOn::Line, Some(p)) => format!("a line matches `{p}`"),
            (WakeOn::Event, Some(p)) => format!("an event matches `{p}`"),
            _ => "it exits".to_string(),
        };
        let event = self.wake_on == WakeOn::Event;
        let title = match (&self.title, event) {
            (Some(title), _) => title.clone(),
            (None, true) => format!("Wake when {until}"),
            (None, false) => format!("Watch {job_id}: wake when {until}"),
        };
        let (target_sense, target_conversation_id) = self.target.clone().unzip();
        let task = ScheduledTask {
            id: id.clone(),
            title,
            prompt: self.prompt,
            schedule: format!("when {until}"),
            next_run_ms: None,
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense,
            target_conversation_id,
            created_by_session: Some(ctx.session_id.clone()),
            status: TASK_WATCHING.into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(now_ms),
            trust: Some(ctx.trust.as_str().into()),
            machine_id: store.machine(),
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for,
        };
        let monitor = JobMonitor {
            job_id: job_id.to_string(),
            command: command.to_string(),
            cwd: cwd.to_string(),
            portable: self.portable,
            copy_epoch: 0,
            control_epoch: 0,
            settings_epoch: 0,
            copy_seen: Vec::new(),
            copy_reason: None,
            wake_on: self.wake_on,
            pattern: self.pattern,
            expires_at_ms,
            max_wakes: self.max_wakes,
            debounce_ms: self.debounce_ms,
            wakes: 0,
            uncounted_wakes: 0,
            offset,
            matched: Vec::new(),
            repeats: Vec::new(),
            left_out: Default::default(),
            matched_since_ms: None,
            to_repeat: Vec::new(),
            ended: None,
            relaunches: 0,
            failed_starts: 0,
            next_start_ms: None,
            running_since_ms: None,
            wake: None,
            paused_from: None,
            resume_job: false,
            start_again: false,
            done: false,
        };
        let monitor_body = serde_json::to_value(&monitor).map_err(|e| e.to_string())?;
        let source = store.tool_source(ctx, now_ms);
        store
            .transaction(|tx| {
                tx.put_local_task(&task, Some(&source))?;
                tx.put_record_from(KIND_JOB_MONITORS, &id, &monitor_body, &source)?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        let mut times = match (self.max_wakes, event) {
            (1, true) => "once".to_string(),
            (1, false) => "once, then stops the job".to_string(),
            (n, _) => format!("up to {n} times"),
        };
        if self.debounce_ms > 0 {
            times += &format!(", each gathering {} seconds", self.debounce_ms / 1_000);
        }
        if let Some((sense, conversation)) = &self.target {
            times += &format!(", in {sense} chat {conversation}");
        }
        let change = how_to_change(&id, event);
        let expires = format_iso8601_utc(expires_at_ms);
        let mut reply = if event {
            json!({
                "watch_id": id,
                "note": format!(
                    "watching events with no model turn; wakes you when {until} ({times}), \
                     until {expires}. {change} list_scheduled_tasks shows it; tune_watch pauses or resumes it; cancel_scheduled_task \
                     `{id}` stops it."
                ),
            })
        } else {
            json!({
                "job_id": job_id,
                "watch_id": id,
                "portable": self.portable,
                "note": format!(
                    "running in the background with no model turn; wakes you when {until} ({times}), \
                     or at {expires} when it expires. {change} list_scheduled_tasks shows it; tune_watch pauses or resumes it, \
                     or restarts its command after you change its script; \
                     cancel_scheduled_task `{id}` stops it and the job."
                ),
            })
        };
        crate::alarms::add_related(store, ctx, names, now_ms, &task, Some(&monitor), &mut reply);
        Ok(reply)
    }
}
