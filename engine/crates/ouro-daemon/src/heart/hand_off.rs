//! Handed-off jobs: `hand_off` moves a long job out of the chat that was asked for it, and that
//! chat is woken when the job ends, asks something or goes quiet, once for each.
//!
//! A job is a one-shot scheduled task with no chat of its own to reach, so it runs in session
//! `scheduled:<id>` with the trust it was handed off with, survives a restart and leaves receipts
//! like any other. What it is for and what the asker hasn't been given yet is a [`HandOff`] record kept
//! under the same id. The [`scan`] that reads job monitors reads these too, with no model turn: it
//! starts a job, gives one that ended an answer that came late, and makes the wake, a reminder that
//! is done once it reached the person, for a session that is no chat. While a turn of that session
//! runs, that turn is told instead ([`InTurn`]) and no other starts. A chat is given the news as a
//! message of its own ([`Host::put_in_chat`]), and its turn decides what to say.

use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_PAUSED, TASK_WATCHING,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, ContentBlock, Message, OsRng, Role, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::now::{NEWS_PREFIX, gist};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::InboundParams;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// A job handed off, kept under the id of the scheduled task that runs it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HandOff {
    /// The session to wake: the chat the job was handed off in.
    asker: String,
    /// The `send_message` arguments that reach the person where they asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_to: Option<Value>,
    /// Who asked for it and where, with the sense they wrote through. `None` when no chat did, and
    /// for a job an older version handed off.
    #[serde(skip_serializing_if = "Option::is_none")]
    asked: Option<(String, InboundParams)>,
    job: String,
    done_when: String,
    /// What the person wrote, letter for letter.
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<String>,
    /// The plan it belongs to and which part, or where one was looked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    part_of: Option<String>,
    /// Who asked for it and where, for a habit it makes. `None` when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<HabitOrigin>,
    /// Shared by the tries at one job until they have all been told of together.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// Which try this is, counted from 1.
    nth: u32,
    /// When its current stretch of work began; 0 until the first.
    pub(crate) began_ms: u64,
    /// When it last finished a step, and the generation its history had then.
    moved_ms: u64,
    seen: u64,
    /// The asker has been told that it stands still, and it still does.
    quiet: bool,
    /// Why its last try failed, while it waits to be tried again.
    #[serde(skip_serializing_if = "Option::is_none")]
    stuck: Option<String>,
    /// What it asked and waits to hear.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) question: Option<String>,
    /// What it has been told since it was handed off and hasn't acted on yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    said: Vec<Said>,
    said_n: u32,
    /// What it wrote that the asker is shown with a link's key hidden, whole: `without_keys` says
    /// it can be looked up, also once the job has written more.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hidden: Vec<String>,
    /// The tasks it scheduled: a guest's task names the chat it serves, not the job that made it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    own: Vec<String>,
    /// The key of its last turn, when the model provider blocked it.
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked: Option<String>,
    /// How its last turn ended, until the asker has been told.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<Ended>,
    /// What the asker hasn't been told yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    news: Option<News>,
    /// The number of the newest piece of news.
    news_n: u32,
    /// The newest reminder made to tell the asker, until the job goes on.
    #[serde(skip_serializing_if = "Option::is_none")]
    wake: Option<Wake>,
    /// Nothing is left to do or tell, unless it is told to go on.
    pub(crate) done: bool,
}

/// A reminder that tells the asker of a job. Making it isn't telling them: its own turn can be
/// refused or fail like any other, and then this is what is left to say so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Wake {
    id: String,
    kind: Kind,
    /// The job stopped before it was done.
    #[serde(default)]
    stopped: bool,
    /// The model refused the job, so nothing sends a later turn to its brief.
    #[serde(default)]
    refused: bool,
    /// When its last try ended with nobody told; 0 while it may still tell them.
    #[serde(default)]
    lost_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Said {
    n: u32,
    text: String,
    /// A turn whose prompt held it has ended without its history showing it.
    #[serde(default)]
    tried: bool,
    /// Its own watch or one-time task woke it; otherwise the asking conversation said it.
    #[serde(default)]
    woke: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Ended {
    /// Why it stopped before it was done; `None` when it finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<String>,
    /// The last thing it wrote, whole.
    text: String,
    /// That another model than the agent's own wrote it, and what to do with that.
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct News {
    kind: Kind,
    text: String,
    /// It ended before it was done.
    #[serde(default)]
    stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Asks,
    Quiet,
    Ended,
}

impl HandOff {
    /// The job as its record holds it. A version before `blocked` kept `refused` with the ending and
    /// the news, and the ending's words as they were; what it still has to tell is kept as careful.
    fn read(mut body: Value) -> serde_json::Result<Self> {
        let refused = |part: &str| body[part]["refused"] == true;
        let (ended, news) = (refused("ended"), refused("news"));
        if (ended || news) && body["blocked"].is_null() {
            body["blocked"] = json!("a turn of an older version");
        }
        if ended {
            body["ended"] = json!({"stopped": "the model refused its turn", "text": ""});
        }
        serde_json::from_value(body)
    }

    fn tell(&mut self, kind: Kind, mut text: String) {
        // It wrote what this quotes for itself; what it asks or finishes with is for the chat.
        if kind == Kind::Quiet {
            self.keep_hidden(&text);
            text = without_keys(&text);
        }
        self.news_n += 1;
        self.news = Some(News {
            kind,
            text,
            stopped: false,
        });
    }

    /// Keeps `text`, which the asker is shown by `without_keys`, if that hides part of it.
    fn keep_hidden(&mut self, text: &str) {
        let text = text.trim();
        if ouro_core::redact::hide_link_keys(text) != text && !self.hidden.iter().any(|t| t == text)
        {
            self.hidden.push(text.into());
        }
    }

    /// Whether nothing it set up wakes it any more: it ended or stopped early.
    fn is_over(&self) -> bool {
        let stopped = |e: &Ended| e.stopped.is_some();
        self.done
            || self.ended.as_ref().is_some_and(stopped)
            || self.news.as_ref().is_some_and(|n| n.kind == Kind::Ended)
    }

    /// The news has reached the asker, or is on its way in a reminder of its own.
    fn told(&mut self) {
        if self.news.take().is_some_and(|n| n.kind == Kind::Ended) {
            self.done = true;
            self.ended = None;
        }
    }

    /// How the news begins, which is how a history is seen to hold it.
    fn head(&self, id: &str) -> String {
        format!(
            "{NEWS_PREFIX} a job you handed off has news (`{id}`, news {}).",
            self.news_n
        )
    }

    /// The news as the asker reads it: what happened, what was asked, and what to do now.
    fn body(&self, id: &str, trust: Trust, kind: Kind, text: &str) -> String {
        let stopped = self.news.as_ref().is_some_and(|n| n.stopped);
        let mut body = match self.blocked.is_some() {
            // The brief may be what was blocked, and would get this turn blocked as well. What the
            // person wrote stays: their chat took it in, and it says which job this is.
            true => format!(
                "{text}\n\nThe job's brief is left out here, because the provider blocked a turn that held it. \
                 Don't look it up: that would put the blocked words back in this turn. Go by the facts here and by what the person asked.\n"
            ),
            false => format!(
                "{text}\n\nThe job: {}\nDone means: {}\n",
                self.job, self.done_when
            ),
        };
        if self.blocked.is_none()
            && let Some(part_of) = &self.part_of
        {
            body.push_str(&format!("Part of: {part_of}\n"));
        }
        if let Some(words) = &self.words {
            body.push_str(&format!("What they asked, in their words:\n{words}\n"));
        }
        // In the chat it was asked in, the turn that reads this answers there.
        let there = |to: &&Value| {
            self.asked.as_ref().is_none_or(|(sense, p)| {
                to["sense"].as_str() != Some(sense)
                    || to["conversation_id"].as_str() != Some(&p.conversation_id)
            })
        };
        let line = match self.answer_to.as_ref().filter(there) {
            Some(to) => format!(
                "Write to them with `send_message` and exactly these arguments, plus `text`: {to}\n"
            ),
            None if self.asked.is_some() => String::new(),
            None => format!(
                "It was handed off in session `{}`, which has no chat to answer in. If someone \
                 waits for this, `send_message` it to them where they talk with you.\n",
                self.asker
            ),
        };
        body.push_str(&line);
        body.push_str(&match kind {
            Kind::Asks => format!(
                "It waits for the answer. If you know it for certain, give it yourself; otherwise \
                 ask them. Pass it on with `hand_off` {}.",
                json!({"id": id, "say": "<the answer, in their words>"})
            ),
            Kind::Quiet => {
                let look = if trust == Trust::Family {
                    format!("See where it stands with `peek_session` on `scheduled:{id}`. ")
                } else {
                    String::new()
                };
                format!(
                    "{look}It goes on by itself if it can. `hand_off` with `id` and `say` tells it \
                     something, and `cancel_scheduled_task` stops it."
                )
            }
            Kind::Ended if self.blocked.is_some() && !stopped => "Give them the result above, and say it hasn't \
                 been checked. Don't read the session of the try that was refused, and don't \
                 repeat, reword or retry what was refused."
                .into(),
            Kind::Ended if self.blocked.is_some() => format!(
                "Give them these facts, in your own words. `hand_off` {} has it go on from here, \
                 and it can be blocked again, so give it only what is left and a different way to reach the goal, never the blocked work reworded.",
                json!({"id": id, "say": "<what is still to do>"})
            ),
            Kind::Ended => format!(
                "Check this against what done means, then give them the result. `hand_off` {} has \
                 it go on from here, with all it has learned.",
                json!({"id": id, "say": "<what is still to do>"})
            ),
        });
        body
    }

    /// What it has been told and not acted on, for the prompt of its next turn.
    pub(crate) fn answers(&self, id: &str) -> String {
        if self.said.is_empty() {
            return String::new();
        }
        let mut text =
            "You have worked on this job before, in this same session: go on from there."
                .to_string();
        for (woke, head) in [
            (false, "Since then the conversation it came from told you:"),
            (true, "What you waited for woke you:"),
        ] {
            let mut said = self.said.iter().filter(|s| s.woke == woke).peekable();
            if said.peek().is_some() {
                text.push_str(&format!(" {head}\n"));
                text.extend(said.map(|s| format!("{}\n{}\n", mark(id, s.n), s.text)));
            }
        }
        text
    }
}

/// How the id of every handed-off job begins.
const PREFIX: &str = "handoff-";

/// The job kept for scheduled task `id`, if it is one that was handed off.
pub(crate) fn of(arc: &ArcStore, id: &str) -> Option<HandOff> {
    let rec = arc.get_record(KIND_HAND_OFFS, id).ok()??;
    HandOff::read(rec.body).ok()
}

/// Whether job `id` set `task` up to go on by: a watch or a task that runs once, for no chat.
fn is_own(id: &str, job: &HandOff, task: &ScheduledTask) -> bool {
    !is_of_one(&task.id)
        && task.one_shot
        && task.target_sense.is_none()
        && (job.own.contains(&task.id)
            || task.created_by_session.as_deref().and_then(job_in) == Some(id))
}

/// Keeps task `task_id`, about to be scheduled in `session`, with the job that runs there, if one
/// does.
pub(crate) fn scheduled(arc: &ArcStore, session: &str, task_id: &str) -> Result<(), String> {
    let Some(id) = job_in(session).filter(|id| of(arc, id).is_some()) else {
        return Ok(());
    };
    update(arc, id, |job, _| {
        job.own.push(task_id.into());
        Ok(())
    })
}

/// The job that set `task` up to go on by, if one did.
fn owner(arc: &ArcStore, task: &ScheduledTask) -> ouro_arc::Result<Option<(String, HandOff)>> {
    Ok(arc.list(KIND_HAND_OFFS)?.into_iter().find_map(|rec| {
        let job = HandOff::read(rec.body).ok()?;
        is_own(&rec.id, &job, task).then_some((rec.id, job))
    }))
}

/// Which of `tasks` a job here set up to go on by.
pub(crate) fn owned(arc: &ArcStore, tasks: &[ScheduledTask]) -> ouro_arc::Result<HashSet<String>> {
    let mut owned = HashSet::new();
    for rec in arc.list(KIND_HAND_OFFS)? {
        let Ok(job) = HandOff::read(rec.body) else {
            continue;
        };
        let own = tasks.iter().filter(|task| is_own(&rec.id, &job, task));
        owned.extend(own.map(|task| task.id.clone()));
    }
    Ok(owned)
}

/// Gives what woke `task` to the unfinished job that set it up, which goes on with `words`, and
/// says what became of it. `None` when no job waits for it, and the task runs a turn of its own.
pub(crate) fn woke(
    arc: &ArcStore,
    task: &ScheduledTask,
    words: &str,
) -> Result<Option<&'static str>, String> {
    let Some((id, job)) = owner(arc, task).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let task = arc.get_scheduled_task(&id).map_err(|e| e.to_string())?;
    if task.as_ref().is_some_and(|t| t.body.status == "cancelled") {
        return Ok(Some("The handed-off job that set it up was cancelled."));
    }
    if job.is_over() || task.is_none_or(|t| arc.elsewhere()(t.body.machine_id.as_deref())) {
        return Ok(None);
    }
    update(arc, &id, |job, _| {
        job.said_n += 1;
        job.said.push(Said {
            n: job.said_n,
            text: words.into(),
            tried: false,
            woke: true,
        });
        Ok(Some("Given to the handed-off job that waits for it."))
    })
}

/// The job that waits for a task, or that was cancelled while it did.
pub(crate) struct Waiting {
    job: String,
    cancelled: bool,
}

/// The job that each of `tasks` is for and nothing else, by the task's id, as [`woke`] decides it.
/// Another machine's job may have no record here, or an old one, so its own task is asked too.
pub(crate) fn woken(
    arc: &ArcStore,
    tasks: &[ScheduledTask],
) -> ouro_arc::Result<HashMap<String, Waiting>> {
    let jobs = arc.list(KIND_HAND_OFFS)?.into_iter();
    let jobs: Vec<(String, HandOff)> = jobs
        .filter_map(|rec| Some((rec.id, serde_json::from_value(rec.body).ok()?)))
        .collect();
    let elsewhere = arc.elsewhere();
    let mut woken = HashMap::new();
    for task in tasks {
        let away = elsewhere(task.machine_id.as_deref());
        let made_in = || {
            let id = task.created_by_session.as_deref().and_then(job_in)?;
            (away && is_job(id) && is_own(id, &HandOff::default(), task)).then_some(id)
        };
        let kept = jobs.iter().find(|(id, job)| is_own(id, job, task));
        let Some(id) = kept.map(|(id, _)| id.as_str()).or_else(made_in) else {
            continue;
        };
        let Some(job) = arc.get_scheduled_task(id)?.map(|t| t.body) else {
            continue;
        };
        let cancelled = job.status == "cancelled";
        let goes_on = !kept.is_some_and(|(_, job)| job.is_over())
            && if away {
                ["active", "running", TASK_WATCHING, TASK_PAUSED].contains(&job.status.as_str())
            } else {
                !elsewhere(job.machine_id.as_deref())
            };
        if cancelled || goes_on {
            let job = id.to_string();
            woken.insert(task.id.clone(), Waiting { job, cancelled });
        }
    }
    Ok(woken)
}

/// How a list says that a task is only for a job, which it names to a turn that may see that job.
pub(crate) fn wakes_only(arc: &ArcStore, waiting: &Waiting, ctx: &ToolContext) -> String {
    let job = waiting.job.as_str();
    let seen = || {
        let task = arc.get_scheduled_task(job).ok().flatten()?.body;
        let here = ouro_hands::alarms::visible_chat(arc, ctx)
            .is_none_or(|chat| task.created_by_session == Some(chat));
        Some(here && is_shown(&task, ctx.trust))
    };
    let who = if job_in(&ctx.session_id) == Some(job) {
        format!("this handed-off job (`{job}`)")
    } else if seen() == Some(true) {
        format!("handed-off job `{job}`")
    } else {
        "the handed-off job that set it".into()
    };
    if waiting.cancelled {
        return format!("nobody: {who} was cancelled, so this starts nothing");
    }
    format!("only {who}, which goes on with the prompt; no separate work starts")
}

/// [`wakes_only`] for one task, for the tools that list the alarms related to a new one.
pub(crate) fn wakes_of(store: Arc<ArcStore>) -> Arc<ouro_hands::alarms::Wakes> {
    Arc::new(move |task, ctx| {
        let woken = woken(&store, std::slice::from_ref(task)).ok()?;
        Some(wakes_only(&store, woken.get(&task.id)?, ctx))
    })
}

/// Whether job `id` finished its turn while a watch or one-time task of its own still runs.
fn waits(arc: &ArcStore, id: &str, job: &HandOff) -> ouro_arc::Result<bool> {
    if job.question.is_some() || job.ended.as_ref().is_none_or(|e| e.stopped.is_some()) {
        return Ok(false);
    }
    let tasks = arc.list_scheduled_tasks()?;
    let mut own = tasks.iter().filter(|task| is_own(id, job, task));
    Ok(own.any(|task| {
        let status = task.status.as_str();
        let due = matches!(status, "active" | "running");
        match monitors::of(arc, &task.id) {
            Some(watch) => !watch.done && (due || status == TASK_WATCHING),
            None => due && task.enabled && task.next_run_ms.is_some(),
        }
    }))
}

/// Whether task `id` is a handed-off job or the wake that tells of one.
///
/// The id says so, because another machine has the wake without the record of its job.
pub(crate) fn is_of_one(id: &str) -> bool {
    id.strip_prefix("wake-").unwrap_or(id).starts_with(PREFIX)
}

/// Whether task `id` is a handed-off job itself. From its start to its end, questions included, it
/// has the work.
pub(crate) fn is_job(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Whether scheduled task `id` only tells the asker a job's news. It quotes the job, and does none
/// of it.
pub(crate) fn is_news_of_one(id: &str) -> bool {
    is_of_one(id) && !is_job(id)
}

/// Whether a turn with `trust` may see `task`: a handed-off job and its wake, only with the trust
/// it was handed off with.
pub(crate) fn is_shown(task: &ScheduledTask, trust: Trust) -> bool {
    resolve_task_trust(task) <= trust || !is_of_one(&task.id)
}

/// Whether `task` stays with the machine it was made on: what `keeps_record` names, or what a
/// handed-off job goes on by.
pub(crate) fn stays(arc: &ArcStore, task: &ScheduledTask) -> ouro_arc::Result<bool> {
    Ok(keeps_record(arc, &task.id) || owner(arc, task)?.is_some())
}

/// Whether task `id` is one that only this machine can see through: a watch, whose job runs here, a
/// handed-off job, which only this machine tells the asker of, or the review of a request for
/// Family, which only this machine has.
pub(crate) fn keeps_record(arc: &ArcStore, id: &str) -> bool {
    monitors::of(arc, id).is_some() || of(arc, id).is_some() || arc.reviews_family_request(id)
}

/// `hand_off` from a turn that would give a habit it makes `origin`. The jobs keep it.
struct HandingOff {
    origin: HabitOrigin,
    store: Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
}

/// `tools`, with a job handed off through them keeping `origin`.
pub(crate) fn asked_by(
    origin: Option<HabitOrigin>,
    store: &Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    let Some(origin) = origin else {
        return tools;
    };
    let handing = HandingOff {
        origin,
        store: Arc::clone(store),
        tools: Arc::clone(&tools),
    };
    Arc::new(CompositeTools::new(vec![Arc::new(handing), tools]))
}

impl ToolExecutor for HandingOff {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.tools.descriptors();
        tools.retain(|d| d.name == "hand_off");
        tools
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let done = self.tools.execute(call, ctx);
        let made: Value = serde_json::from_str(&done.content).unwrap_or_default();
        let ids = made["handed_off"].as_array().into_iter().flatten();
        for id in ids.filter_map(Value::as_str) {
            // The job runs without it too: only who asked would be missing from its habits.
            let _ = update(&self.store, id, |job, _| {
                job.origin = Some(self.origin.clone());
                Ok(())
            });
        }
        done
    }
}

/// Changes job `id` and its task in one transaction. `change` says no with why.
fn update<T>(
    arc: &ArcStore,
    id: &str,
    change: impl FnOnce(&mut HandOff, &ScheduledTask) -> Result<T, String>,
) -> Result<T, String> {
    let missing = || format!("no job `{id}` was handed off here; list_scheduled_tasks shows yours");
    let changed = arc.transaction(|tx| {
        let (Some(rec), Some(task)) = (
            tx.get_record(KIND_HAND_OFFS, id)?,
            tx.get_record(KIND_SCHEDULED_TASKS, id)?,
        ) else {
            return Ok(Err(missing()));
        };
        let mut job = HandOff::read(rec.body)?;
        let done = change(&mut job, &serde_json::from_value(task.body)?);
        if done.is_ok() {
            let body = serde_json::to_value(&job)?;
            tx.cas_update(KIND_HAND_OFFS, id, rec.generation, &body)?;
        }
        Ok(done)
    });
    changed.map_err(|e| e.to_string())?
}

/// `input[key]` as it was written, `None` when missing or blank.
fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().filter(|s| !s.trim().is_empty())
}

/// A message id alone doesn't mean there is a thread. Keep an unknown address (the message
/// may be on another machine), and a thread started since the request by either side.
fn answer_to(store: &ArcStore, host: Option<&Host>, input: &Value) -> Result<Value, String> {
    let to = crate::hands::tools::destination(input).map_err(|e| format!("`answer_to`: {e}"))?;
    let Some(id) = to.in_reply_to else {
        return Ok(input.clone());
    };
    let (transport, chat) = host.map_or_else(
        || (to.sense.into(), to.conversation_id.into()),
        |h| h.goes_to(to.sense, to.conversation_id),
    );
    let reply = store
        .find_payload(REPLY_DESTINATION, &[&transport, &chat, id, to.sense])
        .map_err(|e| format!("could not check the thread for `answer_to`: {e}"))?;
    let mut address = input.clone();
    if let (Some(reply), Some(fields)) = (reply, address.as_object_mut()) {
        if reply.is_null() {
            fields.remove("in_reply_to");
        } else {
            // A short id that is unique now may be ambiguous by the time the job ends.
            fields.insert("in_reply_to".into(), reply);
        }
    }
    Ok(address)
}

// The host journals each message; a directly run turn journals its ReplyTo. Reactions can
// reuse the original id. A send's thread_id alone doesn't put it in a thread, only in_reply_to.
// iMessage accepts an exact id first, then a unique case-insensitive prefix in that chat.
// A message brought by another machine can tell us its address, but its own GUID isn't
// a local prefix candidate. Judge an acknowledgement against ids known when it was sent.
// No row means unknown; JSON null means the main chat; a string names an existing thread.
const REPLY_DESTINATION: &str = "
WITH received AS NOT MATERIALIZED (
    SELECT trim(coalesce(payload ->> '$.params.transport_meta.message_id',
                         payload ->> '$.params.transport_meta.message_guid')) AS id,
           coalesce(nullif(trim(payload ->> '$.params.transport_meta.reply_to.message_id'), ''),
                    nullif(trim(payload ->> '$.params.thread_id'), '')) AS parent,
           received_at_ms AS at, payload ->> '$.params.transport_meta.brought_by' IS NOT NULL AS brought
    FROM inbound_journal
    WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2
      AND coalesce(payload ->> '$.sense_id', transport) = ?4
      AND payload ->> '$.params.transport_meta.reaction' IS NULL
      AND payload ->> '$.params.content_blocks[0].kind' IS NOT 'reaction'
      AND payload ->> '$.params.transport_meta.late_transcript' IS NULL
    UNION ALL
    SELECT trim(payload ->> '$.reply_to.message_id'), nullif(trim(payload ->> '$.reply_to.in_reply_to'), ''),
           received_at_ms, 0
    FROM inbound_journal
    WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') IS NULL
      AND payload ->> '$.reply_to.conversation_id' = ?2 AND payload ->> '$.reply_to.sense' = ?4
), sent AS NOT MATERIALIZED (
    SELECT j.receipt, p.payload ->> '$.in_reply_to' AS parent, j.attempted_at_ms AS at
    FROM side_effect_journal j JOIN side_effect_payloads p USING (idempotency_key)
    WHERE j.action = 'sense.outbound' AND j.status = 'receipt'
      AND p.payload ->> '$.transport' = ?1 AND p.payload ->> '$.conversation_id' = ?2
), ids(id, at) AS (
    SELECT id, at FROM received WHERE NOT brought
    UNION ALL SELECT parent, at FROM received WHERE parent NOT IN
        (SELECT id FROM received WHERE brought AND id IS NOT NULL)
    UNION ALL SELECT receipt ->> '$.external_message_id', at FROM sent
    UNION ALL SELECT part.value, at FROM sent, json_each(receipt, '$.other_message_ids') part
), target AS (
    SELECT CASE WHEN ?1 != 'imessage' OR EXISTS (SELECT 1 FROM received WHERE id = ?3)
        OR EXISTS (SELECT 1 FROM ids WHERE id = ?3)
        THEN ?3 ELSE (SELECT min(id) FROM ids
            WHERE substr(id, 1, length(?3)) = ?3 COLLATE NOCASE HAVING count(DISTINCT id) = 1)
        END AS id
), request AS (
    SELECT t.id, min(m.at) AS at, max(m.parent) AS parent, min(m.brought) AS brought
    FROM target t LEFT JOIN received m ON m.id = t.id WHERE t.id IS NOT NULL GROUP BY t.id
)
SELECT json_quote(CASE WHEN r.brought AND r.parent IS NOT NULL THEN r.parent
  WHEN r.at IS NULL OR r.parent IS NOT NULL
  OR EXISTS (SELECT 1 FROM received WHERE parent = r.id)
  OR EXISTS (
    SELECT 1 FROM sent s WHERE s.at >= r.at AND (s.parent = r.id OR (
        ?1 = 'imessage' AND length(s.parent) > 0
        AND substr(r.id, 1, length(s.parent)) = s.parent COLLATE NOCASE
        AND NOT EXISTS (SELECT 1 FROM ids WHERE id != r.id AND at <= s.at
            AND substr(id, 1, length(s.parent)) = s.parent COLLATE NOCASE)
    ))
  ) THEN r.id END) FROM request r";

/// The `hand_off` tool: hands a job off, says something to one, or asks from inside one.
pub(crate) fn call(
    store: &ArcStore,
    host: Option<&Host>,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, String> {
    ctx.needs_friend("hand_off")?;
    let given = |key: &str| text(input, key).is_some();
    match (given("job"), given("say") || given("id"), given("ask")) {
        (true, false, false) => start(store, host, now_ms, input, ctx),
        (false, true, false) => say(store, input, ctx),
        (false, false, true) => ask(store, redactor, input, ctx),
        _ => Err(
            "pass one of these: `job` with `done_when` to hand a job off, `id` with `say` to tell \
             one something, or `ask` from inside one"
                .into(),
        ),
    }
}

fn start(
    store: &ArcStore,
    host: Option<&Host>,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, String> {
    if of_job(store, &ctx.session_id) {
        return Err(
            "you are in a job that was handed off, and nothing would come back to it from another; \
             use a sub-agent for a part of it"
                .into(),
        );
    }
    let need = |key: &str| text(input, key).ok_or_else(|| format!("`{key}` is required"));
    let (job, done_when, words) = (need("job")?, need("done_when")?, text(input, "words"));
    let part_of = text(input, "part_of");
    let answer_to = match &input["answer_to"] {
        Value::Null => None,
        to if text(to, "sense").is_some() && text(to, "conversation_id").is_some() => {
            Some(answer_to(store, host, to)?)
        }
        _ => {
            return Err(
                "`answer_to` is your turn context's `reply_to`: an object with `sense` and \
                 `conversation_id`, and `in_reply_to` for a thread"
                    .into(),
            );
        }
    };
    if answer_to.is_some() && words.is_none() {
        return Err("`words` is required with `answer_to`: copy what the person wrote".into());
    }
    let tries = match &input["tries"] {
        // Some models write 0 for a number they don't use.
        n if n.is_null() || *n == 0 => 1,
        n => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("`tries` is how many copies of the job run side by side, from 1")?,
    };
    let asker = ouro_hands::chat_of(Some(store), ctx);
    let asked = host.and_then(|host| who_asked(host, &asker, answer_to.as_ref(), ctx.trust));
    let made = format!("{PREFIX}{now_ms}-{}", random_hex(&OsRng, 4));
    let mut ids = Vec::new();
    let mut rows = Vec::new();
    for nth in 1..=tries {
        let id = match tries {
            1 => made.clone(),
            _ => format!("{made}-{nth}"),
        };
        // On lines of its own, since only a whole line names the promise step a job takes.
        let mut prompt = format!(
            "This job was handed to you from a conversation. Do it here, on your own, until it is \
             done.\n\nThe job:\n{job}\nDone means: {done_when}\n"
        );
        if let Some(part_of) = part_of {
            prompt.push_str(&format!(
                "Part of: {part_of}\nIf that names a plan, read it first and do this as part of it, not \
                 beside it.\n"
            ));
        }
        if let Some(words) = words {
            prompt.push_str(&format!("What they asked, in their words:\n{words}\n"));
        }
        if let Some(by) = text(input, "by") {
            prompt.push_str(&format!("Wanted by: {by}\n"));
        }
        if tries > 1 {
            prompt.push_str(&format!(
                "This is try {nth} of {tries}. The others do the same job at the same time, so \
                 keep your files apart from theirs. All the results are read side by side.\n"
            ));
        }
        prompt.push_str(
            "\nYour final text goes back to that conversation, which tells the person, so don't \
             write to them yourself. Make it the whole result. If one of your own tools failed, or \
             left out something this needed, report it with report_friction even if you found a \
             way round it, and say so in the result. When you can't go on without an answer, \
             call `hand_off` with `ask` and end your turn: the answer starts you again \
             here. To wait for something such as CI, don't sit in a call: run `shell` with \
             `wake_on`, or `schedule_task` once with no chat to send to, and end your turn; that \
             starts you again here. Your result goes back only when none of those is left. If you \
             have to stop early, end with why, what is done and which parts are left.",
        );
        let trust = ctx.trust.as_str();
        let mut task = store.wake_task(id.clone(), gist(job), prompt, trust, now_ms);
        task.created_by_session = Some(asker.clone());
        // The scan starts it. A build that doesn't know this kind of job leaves it alone.
        task.status = TASK_WATCHING.into();
        let record = HandOff {
            asker: asker.clone(),
            answer_to: answer_to.clone(),
            asked: asked.clone(),
            job: job.into(),
            done_when: done_when.into(),
            words: words.map(Into::into),
            part_of: part_of.map(Into::into),
            group: (tries > 1).then(|| made.clone()),
            nth,
            ..HandOff::default()
        };
        rows.push((id.clone(), json!(task), json!(record)));
        ids.push(id);
    }
    let saved = store.transaction(|tx| {
        for (id, task, record) in &rows {
            tx.put_record(KIND_SCHEDULED_TASKS, id, task)?;
            tx.put_record(KIND_HAND_OFFS, id, record)?;
        }
        Ok(())
    });
    saved.map_err(|e| e.to_string())?;
    let back = match (&asked, &answer_to) {
        (Some(_), _) => "by a message in the chat that asked",
        (None, Some(_)) => "to be told to the person where they asked",
        (None, None) => "in a turn of your own, since `answer_to` names no chat",
    };
    let unplaced = match part_of {
        Some(_) => "",
        None => {
            " You didn't say which plan this is part of: look for one, and tell the job with `id` and \
             `say`."
        }
    };
    Ok(json!({
        "handed_off": ids,
        "next": format!(
            "It works on its own now. You are woken once each when it ends, asks something or goes \
             quiet, {back}, so don't wait for it or look in on it. Tell the person you're on it.{unplaced}"
        ),
    }))
}

/// Who asked for what `asker` hands off at `trust`, and in which thread its answer goes.
fn who_asked(
    host: &Host,
    asker: &str,
    to: Option<&Value>,
    trust: Trust,
) -> Option<(String, InboundParams)> {
    let field = |key| to.and_then(|to| text(to, key));
    let named = field("sense").zip(field("conversation_id"));
    let (sense, mut asked) = host.asked_by(asker, named, trust)?;
    if named == Some((&sense, &asked.conversation_id))
        && let Some(id) = field("in_reply_to")
    {
        asked.transport_meta["reply_to"] = json!({"message_id": id});
    }
    Some((sense, asked))
}

/// The chat that job `session` was asked for in, when it is `chat` on `sense`.
pub(crate) fn asked_in(
    store: &ArcStore,
    session: &str,
    sense: &str,
    chat: &str,
) -> Option<InboundParams> {
    let (from, asked) = of(store, job_in(session)?)?.asked?;
    (from == sense && asked.conversation_id == chat).then_some(asked)
}

fn say(store: &ArcStore, input: &Value, ctx: &ToolContext) -> Result<Value, String> {
    let (Some(id), Some(words)) = (text(input, "id"), text(input, "say")) else {
        return Err("`id` and `say` go together: which job, and what to tell it".into());
    };
    let elsewhere = store.elsewhere();
    let chat = ouro_hands::chat_of(Some(store), ctx);
    let (next, result) = update(store, id, |job, task| {
        if ctx.trust.is_guest() && job.asker != chat {
            return Err(format!("no job `{id}` was handed off in this chat"));
        }
        if resolve_task_trust(task) > ctx.trust {
            return Err(format!(
                "job `{id}` runs with more trust than this turn has, so this turn can't steer it"
            ));
        }
        if elsewhere(task.machine_id.as_deref()) {
            return Err(format!(
                "job `{id}` runs on another of your machines; tell it there"
            ));
        }
        if task.status == "cancelled" {
            return Err(format!(
                "job `{id}` was cancelled; hand it off again with `job`"
            ));
        }
        let next = match (&job.question, task.status.as_str()) {
            (Some(_), _) => "It has its answer and goes on.",
            (None, "active") if job.stuck.is_some() => {
                "Its last try failed; it reads this when it is tried again."
            }
            (None, "active" | "running" | TASK_WATCHING) => "It reads this at its next step.",
            _ => "It had ended, and goes on from where it was.",
        };
        // It goes on, so its question and its silence are overtaken. A result nobody has heard
        // yet, which may be that of every try, is told here instead.
        job.question = None;
        let result = job.news.take().filter(|n| n.kind == Kind::Ended);
        job.said_n += 1;
        job.said.push(Said {
            n: job.said_n,
            text: words.into(),
            tried: false,
            woke: false,
        });
        job.done = false;
        job.wake = None;
        Ok((next, result.map(|n| n.text)))
    })?;
    let mut told = json!({
        "told": id,
        "next": format!("{next} You are woken again when it has news."),
    });
    if let Some(result) = result {
        told["until_now"] = json!(result);
    }
    Ok(told)
}

fn ask(
    store: &ArcStore,
    redactor: &SecretRedactor,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, String> {
    let question = text(input, "ask").ok_or("`ask` is the question, in words they can answer")?;
    let outside =
        "`ask` works only inside a job that was handed off. Here, put the question in your reply.";
    let id = job_in(&ctx.session_id).ok_or(outside)?;
    of(store, id).ok_or(outside)?;
    update(store, id, |job, _| {
        let question = redactor.redact(question);
        job.tell(Kind::Asks, format!("It asks: {question}"));
        job.question = Some(question);
        Ok(())
    })?;
    Ok(json!({
        "asked": true,
        "next": "End your turn now, with a line on what is done so far. The answer starts you again here.",
    }))
}

/// Whether `session` is a handed-off job's, or a sub-agent's of one.
pub(crate) fn of_job(store: &ArcStore, session: &str) -> bool {
    job_in(session).is_some_and(|id| of(store, id).is_some())
}

/// The id of the task whose turn, or a sub-agent of it, runs in `session`.
pub(crate) fn job_in(session: &str) -> Option<&str> {
    session.strip_prefix("scheduled:")?.split("/sub-").next()
}

fn saved_history(arc: &ArcStore, session: &str) -> Vec<Message> {
    let saved = arc.session_history_blob(session).ok().flatten();
    saved
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// How long the commands the last step still waits for may take by their own time limits. They
/// run one after another; a call with no limit adds nothing.
fn held_ms(history: &[Message]) -> u64 {
    let Some(at) = history.iter().rposition(|m| m.role == Role::Assistant) else {
        return 0;
    };
    let returned = |call: &str| {
        let mut blocks = history[at + 1..].iter().flat_map(|m| &m.content);
        blocks.any(
            |b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call),
        )
    };
    let open = history[at].content.iter().filter_map(|b| match b {
        ContentBlock::ToolUse {
            id, name, input, ..
        } if name == "shell" && !returned(id) => Some(ouro_hands::shell::held_ms(input)),
        _ => None,
    });
    open.fold(0, u64::saturating_add)
}

/// The last thing the agent wrote in `history`.
fn last_text(history: &[Message]) -> String {
    let mut wrote = history.iter().rev().filter(|m| m.role == Role::Assistant);
    wrote
        .find_map(|m| Some(m.text()).filter(|text| !text.trim().is_empty()))
        .unwrap_or_default()
}

/// What a job whose saved history is `history` is doing now, for the chat that waits for it.
fn doing(history: &[Message], redactor: &SecretRedactor) -> String {
    let last = history.iter().rposition(|m| m.role == Role::Assistant);
    let (step, after) = last.map_or((&[][..], &[][..]), |at| history[at..].split_at(1));
    let answered = |id: &str| {
        let mut blocks = after.iter().flat_map(|m| &m.content);
        blocks
            .any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id))
    };
    let calls = step.iter().flat_map(Message::tool_uses);
    let open: Vec<String> = calls
        .filter(|(id, ..)| !answered(id))
        .map(|(_, name, input)| {
            // Hidden while each secret still stands beside its key.
            let clean = redactor.redact_json(&deed(name, input));
            let arg = serde_json::from_str(&clean).map_or(clean, |input| telling_arg(&input));
            let arg = brief(redactor, &arg);
            let name = redactor.redact(name);
            match arg.is_empty() {
                true => format!("`{name}`"),
                false => format!("`{name}`: {arg}"),
            }
        })
        .collect();
    match &open[..] {
        // A turn that goes on after an approval saves its calls only with their results.
        [] => "It shows no call under way, so it is most likely waiting for the model.".into(),
        [call] => format!("It is in one call, which has no result yet:\n- {call}"),
        // The results of a step are saved together, once its last call has ended.
        calls => format!(
            "Its last step made these calls, and none shows a result yet. This can't tell which \
             of them is running:\n- {}",
            calls.join("\n- ")
        ),
    }
}

/// How a turn of a handed-off job went, kept before its task is settled so a restart between the
/// two loses nothing.
pub(crate) struct Went<'a> {
    /// The occurrence whose history belongs to this result, including after a restart.
    pub key: &'a str,
    /// What it wrote, `None` when that is only in its history.
    pub text: Option<&'a str>,
    /// Why it stopped, `None` when it finished.
    pub stopped: Option<String>,
    /// The category and who was asked, when the model provider blocked it.
    pub blocked: Option<(&'a str, &'a [ouro_core::TriedModel])>,
    /// Who wrote its result in place of the agent's own model.
    pub by: Option<&'a ouro_core::ModelFallback>,
    /// It is tried again.
    pub again: bool,
}

/// `read` is the job as it was when the turn's prompt was written.
pub(crate) fn went(arc: &ArcStore, id: &str, read: &HandOff, went: Went<'_>) -> Result<(), String> {
    let session = format!("scheduled:{id}");
    let seen = arc
        .session_history_generation(&session)
        .map_err(|e| e.to_string())?;
    let history = saved_history(arc, &session);
    let turn = crate::resume::span(&history, went.key)
        .map(|(_, start, end)| &history[start..end])
        .unwrap_or_default();
    update(arc, id, |job, _| {
        if went.blocked.is_some() && job.blocked.as_deref() == Some(went.key) {
            // A daemon that stopped just after it kept this.
            return Ok(());
        }
        job.seen = seen;
        if went.again {
            job.stuck = went.stopped;
            return Ok(());
        }
        job.stuck = None;
        // A turn picked up after a restart may never have shown it what it was told since, so only
        // what its history shows is dropped, and the rest starts it again.
        job.said.retain(|s| heard(&history, id, s.n) != Some(true));
        let blocked = (went.blocked)
            .map(|(category, tried)| crate::left_out::blocked_job(category, tried, turn));
        let wrote = blocked
            .is_some()
            .then(|| crate::left_out::wrote(arc, went.key, turn));
        job.blocked = blocked.is_some().then(|| went.key.to_string());
        if blocked.is_some() {
            // It went on after its chat was told that it had stopped.
            job.done = false;
        }
        let mut stopped = blocked.or(went.stopped);
        let known = read.said.last().map_or(0, |s| s.n);
        // Words that came later start it again anyway, and these go with them.
        if job.said.last().is_none_or(|s| s.n <= known) {
            // Otherwise words start it again once, and never one that can't get on.
            let give_up = stopped.is_some() || job.said.iter().all(|s| s.tried);
            let lost = give_up.then(|| std::mem::take(&mut job.said));
            if let Some(lost) = lost.filter(|l| !l.is_empty()) {
                let why = stopped.get_or_insert_with(|| "its turn ended before it began".into());
                for said in lost {
                    if job.blocked.is_some() {
                        why.push_str("; it didn't get to what it was last told");
                    } else {
                        why.push_str(&format!("; it didn't get to \"{}\"", said.text));
                    }
                }
            }
        }
        for said in job.said.iter_mut().filter(|s| s.n <= known) {
            said.tried = true;
        }
        let mut ended = match wrote {
            // Even an empty write is no reason to fetch the raw text of a blocked turn.
            Some(text) => Ended {
                text,
                stopped,
                by: None,
            },
            None => ending(turn, went.text, stopped),
        };
        if ended.stopped.is_none() && !ended.text.trim().is_empty() {
            ended.by = went.by.map(ouro_core::ModelFallback::told);
        }
        // News that still waits is of the stop before this one, and would be all they hear.
        let waits = (job.news.as_ref())
            .filter(|n| went.blocked.is_some() && n.kind == Kind::Ended)
            .map(|n| {
                let text = format!(
                    "{}\n\nIt has gone on since. {}",
                    crate::left_out::unblocked(arc, went.key, &n.text),
                    how_it_ended(&ended)
                );
                // A result in it still counts.
                (text, n.stopped)
            });
        job.ended = Some(ended);
        if let Some((text, stopped)) = waits {
            job.tell(Kind::Ended, text);
            if let Some(news) = &mut job.news {
                news.stopped = stopped;
            }
        }
        Ok(())
    })
}

/// Only a terminal reply is a result. Earlier words are progress, quoted only with a stop reason.
fn ending(history: &[Message], text: Option<&str>, stopped: Option<String>) -> Ended {
    let reply = text
        .map(str::to_string)
        .or_else(|| ouro_core::turn::finished_reply(history));
    let stopped = stopped.or_else(|| {
        reply
            .as_ref()
            .is_none_or(|t| t.trim().is_empty())
            .then(|| "its turn ended without a final reply, so it gave no result".into())
    });
    let text = match stopped {
        None => reply.unwrap_or_default(),
        Some(_) => reply
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| last_text(history)),
    };
    Ended {
        stopped,
        text,
        by: None,
    }
}

/// A job as one pass of the scan reads and changes it.
struct Row {
    id: String,
    generation: u64,
    kept: HandOff,
    job: HandOff,
    task: Option<Record<ScheduledTask>>,
}

impl Row {
    fn status(&self) -> &str {
        self.task.as_ref().map_or("cancelled", |t| &t.body.status)
    }

    /// Its work is over: nothing more comes of it unless it is told something.
    fn is_over(&self) -> bool {
        self.job.done
            || self.status() == "cancelled"
            || !matches!(self.status(), "active" | "running" | TASK_WATCHING)
                && self.job.ended.is_some()
                && self.job.said.is_empty()
                && self.job.question.is_none()
    }
}

/// Cancels what the cancelled jobs would have gone on by, which would carry on work that was
/// stopped. A turn that was at work when its job was cancelled can still set something up after.
fn cancel_left(arc: &ArcStore) -> ouro_arc::Result<()> {
    let elsewhere = arc.elsewhere();
    let mut tasks = arc.list_scheduled_tasks()?;
    let cancelled: HashSet<String> = tasks
        .iter()
        .filter(|t| is_job(&t.id) && t.status == "cancelled")
        .map(|t| t.id.clone())
        .collect();
    if cancelled.is_empty() {
        return Ok(());
    }
    tasks.retain(|t| {
        let left = ["active", "running", TASK_WATCHING, TASK_PAUSED];
        left.contains(&t.status.as_str()) && !elsewhere(t.machine_id.as_deref())
    });
    for task in tasks {
        if owner(arc, &task)?.is_some_and(|(id, _)| cancelled.contains(&id)) {
            arc.cancel_scheduled_task(&task.id)?;
        }
    }
    Ok(())
}

/// Starts the jobs that can go on, and wakes the chats that jobs have news for.
pub(crate) fn scan(
    arc: &ArcStore,
    host: Option<&Host>,
    redactor: &SecretRedactor,
    now_ms: u64,
    quiet_after_ms: u64,
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    cancel_left(arc)?;
    let elsewhere = arc.elsewhere();
    let mut rows = Vec::new();
    for rec in arc.list(KIND_HAND_OFFS)? {
        let job = match HandOff::read(rec.body) {
            Ok(job) => job,
            Err(e) => {
                scan.errors.push(format!("job `{}`: {e}", rec.id));
                continue;
            }
        };
        // A try that is over is still read with the others, until they have all been told of.
        if job.done && job.group.is_none() {
            continue;
        }
        let task = arc.get_scheduled_task(&rec.id)?;
        if task
            .as_ref()
            .is_some_and(|t| elsewhere(t.body.machine_id.as_deref()))
        {
            continue;
        }
        rows.push(Row {
            id: rec.id,
            generation: rec.generation,
            kept: job.clone(),
            job,
            task,
        });
    }
    for row in &mut rows {
        if row.job.done {
            continue;
        }
        if let Err(e) = step(arc, redactor, row, now_ms, quiet_after_ms, scan) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
        }
    }
    for at in 0..rows.len() {
        let row = &rows[at];
        let told = row.job.news.as_ref().map(|n| n.kind);
        if row.job.done || !row.is_over() || told == Some(Kind::Ended) {
            continue;
        }
        let tries: Vec<usize> = match &row.job.group {
            Some(group) => {
                let mut same: Vec<usize> = (0..rows.len())
                    .filter(|i| rows[*i].job.group.as_ref() == Some(group))
                    .collect();
                same.sort_by_key(|i| rows[*i].job.nth);
                same
            }
            None => vec![at],
        };
        if !tries.iter().all(|i| rows[*i].is_over()) {
            continue;
        }
        let ended = |row: &Row| {
            row.job
                .ended
                .as_ref()
                .map_or_else(|| "It was cancelled.".to_string(), how_it_ended)
        };
        let text = match tries.len() {
            1 => ended(&rows[at]),
            _ => {
                let each = tries.iter().map(|i| {
                    let row = &rows[*i];
                    format!("Try {} (`{}`): {}", row.job.nth, row.id, ended(row))
                });
                let each: Vec<String> = each.collect();
                format!(
                    "All {} tries are over.\n\n{}",
                    tries.len(),
                    each.join("\n\n")
                )
            }
        };
        rows[at].job.blocked = tries.iter().find_map(|i| rows[*i].job.blocked.clone());
        // One result is enough for the work to be done.
        let stopped = !(tries.iter())
            .filter_map(|i| rows[*i].job.ended.as_ref())
            .any(|e| e.stopped.is_none());
        rows[at].job.tell(Kind::Ended, text);
        if let Some(news) = &mut rows[at].job.news {
            news.stopped = stopped;
        }
        for i in tries {
            let ended = rows[i].job.ended.clone();
            if let Some(ended) = ended.filter(|e| e.stopped.is_some()) {
                rows[i].job.keep_hidden(&ended.text);
            }
            rows[i].job.group = None;
            if i != at {
                rows[i].job.done = true;
                rows[i].job.ended = None;
            }
        }
        // Together, so no try is told of twice or lost.
        let rows: Vec<&Row> = rows.iter().filter(|r| r.job != r.kept).collect();
        save(arc, &rows, None)?;
        return self::scan(arc, host, redactor, now_ms, quiet_after_ms, scan);
    }
    for row in &mut rows {
        if let Err(e) = wake(arc, host, redactor, row, now_ms, scan) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
        }
    }
    Ok(())
}

/// What a job wrote for itself before it was over, its links' keys hidden.
fn without_keys(text: &str) -> String {
    let shown = ouro_core::redact::hide_link_keys(text);
    let how = if shown == text { "" } else { WHOLE_NOTE };
    shown + how
}

const WHOLE_NOTE: &str = "\n(Where a link reads [REDACTED:link-key], its key lets anyone in; \
    list_scheduled_tasks with the job's `id` shows this whole in `wrote`, read from the machine \
    the job ran on. A guest's chat finds the job only on that machine.)";

/// What job `id` wrote that its asker was shown with a link's key hidden, whole and oldest first.
pub(crate) fn wrote(arc: &ArcStore, id: &str, machine: Option<&str>) -> Option<Value> {
    let job = of(arc, id)?;
    // A copied database has the job as it was then.
    if arc.elsewhere()(machine) {
        return Some(json!("only the job's own `machine` can show this"));
    }
    (!job.hidden.is_empty()).then(|| json!(job.hidden))
}

fn how_it_ended(ended: &Ended) -> String {
    let text = ended.text.trim();
    let how = match (&ended.stopped, text.is_empty()) {
        (None, false) => format!("It finished, and says:\n{text}"),
        (None, true) => "It ended without writing a result.".into(),
        (Some(why), true) => {
            format!("It stopped early: {why}. It wrote nothing, so all of it may be left.")
        }
        (Some(why), false) => format!(
            "It stopped early: {why}. Whatever this doesn't show as done is left. The last thing it \
             wrote:\n{}",
            without_keys(text)
        ),
    };
    match &ended.by {
        Some(by) => format!("{how}\n\n{by}"),
        None => how,
    }
}

/// Moves one job on by what its task and its history show now, and keeps that.
fn step(
    arc: &ArcStore,
    redactor: &SecretRedactor,
    row: &mut Row,
    now_ms: u64,
    quiet_after_ms: u64,
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    let session = format!("scheduled:{}", row.id);
    let job = &mut row.job;
    let Some(rec) = row.task.as_mut().filter(|t| t.body.status != "cancelled") else {
        // Whoever cancelled it knows. A try keeps its place beside the others.
        job.news = None;
        job.question = None;
        job.said.clear();
        job.ended = None;
        job.done = true;
        return save_step(arc, row, None);
    };
    let before = rec.body.clone();
    let task = &mut rec.body;
    let mut starts = false;
    match task.status.as_str() {
        "active" | "running" => {
            let seen = arc.session_history_generation(&session)?;
            if seen != job.seen {
                (job.seen, job.moved_ms) = (seen, now_ms);
                (job.quiet, job.stuck) = (false, None);
                if job.news.as_ref().is_some_and(|n| n.kind == Kind::Quiet) {
                    job.news = None;
                }
            }
            // One that waits for its turn stands still only if its last try failed. A restart
            // claims it afresh, so the time the machine was off doesn't count.
            let since = job.moved_ms.max(task.claimed_at_ms.unwrap_or_default());
            let works = task.status == "running" || job.stuck.is_some();
            let waited = now_ms.saturating_sub(since);
            let slow = works && waited >= quiet_after_ms && !job.quiet && job.question.is_none();
            let history = match slow {
                true => saved_history(arc, &session),
                false => Vec::new(),
            };
            // Until its turn saves a step, the history is of the turn before it. A tick looks
            // for new history before it claims, at the same time.
            let saved_since = job.moved_ms > task.claimed_at_ms.unwrap_or_default();
            let step: &[Message] = if saved_since { &history } else { &[] };
            // A command that is still within its time limit isn't stuck yet.
            if slow && (task.status != "running" || waited >= held_ms(step)) {
                job.quiet = true;
                let minutes = waited / 60_000;
                let now = || doing(step, redactor);
                let why = match &job.stuck {
                    None => now(),
                    Some(why) if task.status == "running" => {
                        format!("The try before this one failed ({why}). {}", now())
                    }
                    Some(why) => {
                        format!("Its last try failed ({why}), and it will be tried again.")
                    }
                };
                let wrote = last_text(&history);
                let wrote = match wrote.trim() {
                    "" => String::new(),
                    wrote => format!("\nThe last thing it wrote:\n{wrote}"),
                };
                job.tell(
                    Kind::Quiet,
                    format!(
                        "It has gone quiet: no step finished for {minutes} minutes. {why}{wrote}"
                    ),
                );
            }
        }
        _ if job.began_ms == 0 || !job.said.is_empty() => {
            starts = true;
            task.status = "active".into();
            task.enabled = true;
            // Each stretch of work has a due time of its own, which is what names its turn.
            let after_last = task.last_run_ms.map_or(0, |at| at + 1);
            task.next_run_ms = Some(now_ms.max(after_last));
            (job.began_ms, job.moved_ms) = (now_ms.max(1), now_ms);
            (job.quiet, job.stuck, job.ended) = (false, None, None);
            job.blocked = None;
        }
        // What it waited for is gone, so it is over.
        TASK_WATCHING
            if job.question.is_none() && job.ended.is_some() && !waits(arc, &row.id, job)? =>
        {
            task.status = "completed".into();
            task.enabled = false;
        }
        TASK_WATCHING => {}
        _ if job.question.is_some() => {
            task.status = TASK_WATCHING.into();
            task.enabled = true;
        }
        status if job.ended.is_none() => {
            // A build that doesn't keep how it went ran it.
            let history = saved_history(arc, &session);
            let at = crate::resume::opened(&history);
            let current = history.get(at).and_then(crate::resume::turn_key);
            let current = current
                .and_then(|key| key.rsplit_once(':')?.1.parse::<u64>().ok())
                .is_some_and(|due| due >= job.began_ms);
            let turn = if current { &history[at..] } else { &[] };
            job.ended = Some(ending(
                turn,
                None,
                (status == "failed").then(|| "its turn failed".into()),
            ));
        }
        _ if waits(arc, &row.id, job)? => {
            task.status = TASK_WATCHING.into();
            task.enabled = true;
        }
        _ => {}
    }
    let changed = (*task != before).then_some(rec.generation);
    save_step(arc, row, changed)?;
    if starts {
        scan.fired.push(row.id.clone());
    }
    Ok(())
}

fn save_step(arc: &ArcStore, row: &mut Row, task: Option<u64>) -> ouro_arc::Result<()> {
    if row.job == row.kept && task.is_none() {
        return Ok(());
    }
    arc.transaction(|tx| {
        let body = serde_json::to_value(&row.job)?;
        tx.cas_update(KIND_HAND_OFFS, &row.id, row.generation, &body)?;
        if let Some((generation, rec)) = task.zip(row.task.as_ref()) {
            let body = serde_json::to_value(&rec.body)?;
            tx.cas_update(KIND_SCHEDULED_TASKS, &row.id, generation, &body)?;
        }
        Ok(())
    })?;
    row.generation += 1;
    row.kept = row.job.clone();
    Ok(())
}

fn save(arc: &ArcStore, rows: &[&Row], wake: Option<&ScheduledTask>) -> ouro_arc::Result<()> {
    arc.transaction(|tx| {
        for row in rows {
            let body = serde_json::to_value(&row.job)?;
            tx.cas_update(KIND_HAND_OFFS, &row.id, row.generation, &body)?;
        }
        if let Some(wake) = wake {
            tx.put_record(KIND_SCHEDULED_TASKS, &wake.id, &serde_json::to_value(wake)?)?;
        }
        Ok(())
    })
}

/// Puts the job's news in the chat that asked, or makes the reminder that tells an asker with no
/// chat, unless a turn of theirs is running, which reads it itself.
fn wake(
    arc: &ArcStore,
    host: Option<&Host>,
    redactor: &SecretRedactor,
    row: &mut Row,
    now_ms: u64,
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    let (Some(news), Some(task)) = (row.job.news.clone(), &row.task) else {
        return Ok(());
    };
    let trust = resolve_task_trust(&task.body);
    // A sense that was since removed leaves the reminder to say it.
    let gone = |(sense, _): &mut (String, _)| host.is_some_and(|host| !host.has_sense(sense));
    row.job.asked.take_if(gone);
    if row.job.asked.is_none() {
        if turn_that_may_hear(arc, &row.job.asker, trust) {
            return Ok(());
        }
        let to = row.job.answer_to.as_ref();
        row.job.asked = host.and_then(|host| who_asked(host, &row.job.asker, to, trust));
    }
    let what = match news.kind {
        Kind::Asks => "A job you handed off asks something",
        Kind::Quiet => "A job you handed off has gone quiet",
        Kind::Ended => "A job you handed off is over",
    };
    let body = row.job.body(&row.id, trust, news.kind, &news.text);
    if let Some((sense, asked)) = &row.job.asked {
        // It waits here until the senses run. The key makes a second try of the same news harmless.
        let Some(host) = host else { return Ok(()) };
        let true_at = ouro_arc::format_iso8601_utc(match news.kind {
            Kind::Asks => row.job.moved_ms.max(row.job.began_ms),
            _ => now_ms,
        });
        let text = redactor.redact(&format!("{what}. This was so at {true_at}.\n{body}"));
        let (from, key) = (
            format!("scheduled:{}", row.id),
            format!("job:{}:{}", row.id, row.job.news_n),
        );
        if let Err(e) = host.put_in_chat(sense, asked, &from, trust, &key, &text) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
            return Ok(());
        }
        row.job.told();
        return save(arc, &[row], None);
    }
    let mut wake = arc.wake_task(
        format!("wake-{}-{}", row.id, row.job.news_n),
        match row.job.blocked.is_some() {
            true => what.into(),
            false => format!("{what}: {}", task.body.title),
        },
        format!("{what}.\n{body}"),
        trust.as_str(),
        now_ms,
    );
    wake.created_by_session = Some(row.job.asker.clone());
    if let Some(to) = &row.job.answer_to {
        wake.target_sense = text(to, "sense").map(Into::into);
        wake.target_conversation_id = text(to, "conversation_id").map(Into::into);
        wake.target_in_reply_to = text(to, "in_reply_to").map(Into::into);
    }
    row.job.wake = Some(Wake {
        id: wake.id.clone(),
        kind: news.kind,
        stopped: news.stopped,
        // With a result to give, there is something to read.
        refused: row.job.blocked.is_some() && news.stopped,
        lost_ms: 0,
    });
    row.job.told();
    save(arc, &[row], Some(&wake))?;
    scan.fired.push(wake.id);
    Ok(())
}

/// Reminder `wake_id` won't run again and told nobody, which the board then shows.
/// Kept before the reminder is settled, so a restart between the two loses nothing. A reminder of
/// anything but a job of this machine's is left as it is.
pub(crate) fn wake_lost(arc: &ArcStore, wake_id: &str, now_ms: u64) -> Result<(), String> {
    let Some((id, _)) = wake_id
        .strip_prefix("wake-")
        .and_then(|rest| rest.rsplit_once('-'))
    else {
        return Ok(());
    };
    if of(arc, id).is_none() {
        return Ok(());
    }
    update(arc, id, |job, _| {
        if let Some(wake) = job.wake.as_mut().filter(|w| w.id == wake_id) {
            wake.lost_ms = now_ms.max(1);
        }
        Ok(())
    })
}

/// Whether the chat `to` may get a fixed line in place of reminder `wake_id`. News of a job goes
/// only to the chat that asked for it, unless the job's trust reaches every chat.
pub(crate) fn may_tell(arc: &ArcStore, wake_id: &str, to: (&str, &str)) -> bool {
    let job = wake_id
        .strip_prefix("wake-")
        .and_then(|rest| rest.rsplit_once('-'))
        .filter(|(id, _)| of(arc, id).is_some());
    let Some((id, _)) = job else { return true };
    let Ok(Some(task)) = arc.get_scheduled_task(id) else {
        return false;
    };
    resolve_task_trust(&task.body) == Trust::Family
        || super::asks::chat_of(arc, &task.body).is_some_and(|(s, c)| (&*s, &*c) == to)
}

/// A job whose end or question reached nobody, for the board. It holds none of the job's words:
/// they may be what a model refused.
pub(crate) struct Unheard {
    pub id: String,
    /// The reminder that was lost, which holds the news.
    pub wake: String,
    pub asker: String,
    pub since_ms: u64,
    pub asks: bool,
    pub stopped: bool,
    pub refused: bool,
}

/// The jobs whose news was lost with the reminder that carried it, until each goes on or is
/// cancelled.
pub(crate) fn unheard(arc: &ArcStore) -> Vec<Unheard> {
    let elsewhere = arc.elsewhere();
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let jobs = jobs.filter_map(|rec| {
        let job = HandOff::read(rec.body).ok()?;
        // One that went quiet still works, and its end is told.
        let wake = job
            .wake
            .filter(|w| w.lost_ms > 0 && w.kind != Kind::Quiet)?;
        let task = |id: &str| Some(arc.get_scheduled_task(id).ok()??.body);
        let of_job = task(&rec.id)?;
        let lost = task(&wake.id)?.status == "failed"
            && of_job.status != "cancelled"
            && !elsewhere(of_job.machine_id.as_deref());
        lost.then_some(Unheard {
            id: rec.id,
            wake: wake.id,
            asker: job.asker,
            since_ms: wake.lost_ms,
            asks: wake.kind == Kind::Asks,
            stopped: wake.stopped,
            refused: wake.refused,
        })
    });
    jobs.collect()
}

/// Whether the model has answered since `history` showed the text beginning with `head`; `None`
/// when it doesn't show it.
fn answered(history: &[Message], head: &str) -> Option<bool> {
    answered_since(history, |text| text.starts_with(head))
}

fn answered_since(history: &[Message], shows: impl Fn(&str) -> bool) -> Option<bool> {
    let shows = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if shows(text));
    let mut rest = history
        .iter()
        .skip_while(|m| m.role != Role::User || !m.content.iter().any(shows));
    rest.next()?;
    Some(rest.any(|m| m.role == Role::Assistant))
}

/// What marks the `n`th thing job `id` was told, in the prompt or the news that shows it.
fn mark(id: &str, n: u32) -> String {
    format!("(`{id}`, word {n})")
}

/// Whether job `id` has answered since its history showed the `n`th thing it was told.
fn heard(history: &[Message], id: &str, n: u32) -> Option<bool> {
    let mark = mark(id, n);
    answered_since(history, |text| text.contains(&mark))
}

type Running = HashMap<(PathBuf, String), Vec<(CancelToken, Trust)>>;

/// The turns running in this process and their trust, by their bundle's database and session.
fn running_turns() -> MutexGuard<'static, Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn runs in `session` that may hear what a job with `trust` says. One left behind for
/// dead may never return, so it hears nothing.
fn turn_that_may_hear(arc: &ArcStore, session: &str, trust: Trust) -> bool {
    running_turns()
        .get(&turn_key(arc, session))
        .is_some_and(|turns| {
            turns
                .iter()
                .any(|(turn, may)| *may >= trust && !turn.is_abandoned())
        })
}

/// A running turn's hold on the news of the jobs its chat handed off, and on what its own job is
/// told, until it is dropped.
pub(crate) struct InTurn<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    turn: CancelToken,
    trust: Trust,
}

impl<'a> InTurn<'a> {
    pub(crate) fn begin(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        turn: &CancelToken,
        trust: Trust,
    ) -> Self {
        let key = turn_key(arc, session);
        let running = (turn.clone(), trust);
        running_turns()
            .entry(key.clone())
            .or_default()
            .push(running);
        Self {
            arc,
            redactor,
            key,
            turn: turn.clone(),
            trust,
        }
    }

    /// The news held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        let news = news(self.arc, &self.key.1, self.trust, history);
        news.iter().map(|text| self.redactor.redact(text)).collect()
    }

    /// Ends the hold. When the turn `finished` its work, what the model answered after is told;
    /// the rest is told by the next scan.
    pub(crate) fn end(self, history: &[Message], finished: bool) {
        if finished {
            settle(self.arc, &self.key.1, self.trust, history);
        }
    }
}

impl Drop for InTurn<'_> {
    fn drop(&mut self) {
        let mut running = running_turns();
        if let Some(turns) = running.get_mut(&self.key) {
            turns.retain(|(turn, _)| !turn.shares_mailbox(&self.turn));
            if turns.is_empty() {
                running.remove(&self.key);
            }
        }
    }
}

/// What a running turn in `session` hasn't read yet: the news of the jobs its chat handed off,
/// the questions that wait for an answer from there, and what its own job has been told.
fn news(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) -> Vec<String> {
    let mut news = Vec::new();
    if let Some(id) = session.strip_prefix("scheduled:")
        && let Some(job) = of(arc, id)
    {
        let task = arc.get_scheduled_task(id).ok().flatten();
        let head = format!("{NEWS_PREFIX} this job (`{id}`) was cancelled.");
        if task.is_some_and(|t| t.body.status == "cancelled") && answered(history, &head).is_none()
        {
            news.push(format!("{head} Stop now: nobody waits for its result."));
        }
        for said in &job.said {
            if heard(history, id, said.n).is_none() {
                let mark = mark(id, said.n);
                let from = if said.woke {
                    "what this job waited for woke it"
                } else {
                    "the conversation this job came from tells you"
                };
                news.push(format!("{NEWS_PREFIX} {from} {mark}:\n{}", said.text));
            }
        }
    }
    for (id, job) in asked_here(arc, session, trust) {
        let head = job.head(&id);
        if answered(history, &head).is_some() {
            continue;
        }
        let said = match (&job.news, &job.question) {
            (Some(news), _) => job.body(&id, trust, news.kind, &news.text),
            (None, Some(question)) => {
                let text = format!("It asked, and still waits for the answer: {question}");
                job.body(&id, trust, Kind::Asks, &text)
            }
            (None, None) => continue,
        };
        news.push(format!("{head}\n{said}"));
    }
    news
}

/// Marks what the model of a turn that finished in `session` answered after as told.
fn settle(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) {
    // Unsaved, it is told again: twice rather than never.
    if let Some(id) = session.strip_prefix("scheduled:")
        && of(arc, id).is_some_and(|job| !job.said.is_empty())
    {
        let _ = update(arc, id, |job, _| {
            job.said.retain(|s| heard(history, id, s.n) != Some(true));
            Ok(())
        });
    }
    for (id, job) in asked_here(arc, session, trust) {
        let head = job.head(&id);
        if job.news.is_some() && answered(history, &head) == Some(true) {
            let _ = update(arc, &id, |job, _| {
                if job.head(&id) == head {
                    job.told();
                }
                Ok(())
            });
        }
    }
}

/// The unfinished jobs handed off in `session`, which is no chat, that a turn with `trust` may hear
/// of.
fn asked_here(arc: &ArcStore, session: &str, trust: Trust) -> Vec<(String, HandOff)> {
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let jobs = jobs.filter_map(|rec| {
        let job = HandOff::read(rec.body).ok()?;
        if job.done || job.asker != session || job.asked.is_some() {
            return None;
        }
        let task = arc.get_scheduled_task(&rec.id).ok()??.body;
        let may = task.status != "cancelled"
            && resolve_task_trust(&task) <= trust
            && !arc.elsewhere()(task.machine_id.as_deref());
        may.then_some((rec.id, job))
    });
    jobs.collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod turn_tests {
    use super::*;

    #[test]
    fn an_older_turn_ending_leaves_the_newer_turn_to_hear_news() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = SecretRedactor::new();
        let older = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Friend);
        let newer = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Family);
        drop(older);
        assert!(turn_that_may_hear(&arc, "chat", Trust::Family));
        drop(newer);
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Friend));
    }

    #[test]
    fn overlapping_turns_hold_only_news_they_may_hear() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = SecretRedactor::new();
        let older = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Family);
        let newer = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Friend);
        let another = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Friend);
        assert!(turn_that_may_hear(&arc, "chat", Trust::Family));
        drop(older);
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Family));
        assert!(turn_that_may_hear(&arc, "chat", Trust::Friend));
        drop(newer);
        assert!(turn_that_may_hear(&arc, "chat", Trust::Friend));
        drop(another);
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Friend));
    }

    #[test]
    fn a_turn_left_behind_for_dead_holds_no_news() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = SecretRedactor::new();
        let stuck = CancelToken::new();
        let older = InTurn::begin(&arc, &redactor, "chat", &stuck, Trust::Family);
        stuck.abandon();
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Friend));
        let newer = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Friend);
        assert!(turn_that_may_hear(&arc, "chat", Trust::Friend));
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Family));
        drop(newer);
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Friend));
        drop(older);
        assert!(running_turns().get(&turn_key(&arc, "chat")).is_none());
    }

    #[test]
    fn news_waits_for_the_remaining_turn_then_wakes_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = SecretRedactor::new();
        let task = arc.wake_task("job".into(), "Job".into(), "Work".into(), "family", 1);
        arc.put_record(
            KIND_SCHEDULED_TASKS,
            "job",
            &serde_json::to_value(task).unwrap(),
        )
        .unwrap();
        let mut job = HandOff {
            asker: "chat".into(),
            job: "Work".into(),
            ..HandOff::default()
        };
        job.tell(Kind::Asks, "Which one?".into());
        arc.put_record(KIND_HAND_OFFS, "job", &serde_json::to_value(&job).unwrap())
            .unwrap();
        let record = arc.list(KIND_HAND_OFFS).unwrap().pop().unwrap();
        let mut row = Row {
            id: "job".into(),
            generation: record.generation,
            kept: job.clone(),
            job,
            task: arc.get_scheduled_task("job").unwrap(),
        };
        let older = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Family);
        let newer = InTurn::begin(&arc, &redactor, "chat", &CancelToken::new(), Trust::Family);
        drop(older);
        let mut scan = Scan::default();
        wake(&arc, None, &redactor, &mut row, 2, &mut scan).unwrap();
        assert!(scan.fired.is_empty());
        assert!(
            newer
                .news(&[])
                .iter()
                .any(|text| text.contains("Which one?"))
        );
        drop(newer);
        wake(&arc, None, &redactor, &mut row, 3, &mut scan).unwrap();
        assert_eq!(scan.fired, ["wake-job-1"]);
        let wake = arc.get_scheduled_task("wake-job-1").unwrap().unwrap();
        assert!(wake.body.prompt.contains("Which one?"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// It was refused before an update, and its chat hears of it after.
    #[test]
    fn what_an_older_version_kept_of_a_refusal_stays_out() {
        let mut body = serde_json::to_value(HandOff {
            job: "the brief".into(),
            ..Default::default()
        })
        .unwrap();
        body["news"] = json!({"kind": "ended", "text": "", "stopped": true, "refused": true});
        body["ended"] = json!({"stopped": "why", "refused": true, "text": "the words"});
        let job = HandOff::read(body).unwrap();
        let told = job.body("handoff-1", Trust::Family, Kind::Ended, "It stopped.");
        assert!(!told.contains("the brief"), "{told}");
        let ended = how_it_ended(job.ended.as_ref().unwrap());
        assert!(!ended.contains("the words"), "{ended}");
    }

    /// Its chat is busy and hasn't heard yet that the job stopped for a yes, when the job goes on
    /// and is blocked. One piece of news holds both, and keeping the block twice adds nothing.
    #[test]
    fn a_block_joins_news_that_still_waits() {
        for stopped in [true, false] {
            a_block_joins(stopped);
        }
    }

    /// `stopped` is `false` when another try's result is in the news that waits.
    fn a_block_joins(stopped: bool) {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let mut job = HandOff::default();
        job.tell(Kind::Ended, "It waits for a yes.".into());
        job.news.as_mut().unwrap().stopped = stopped;
        let body = serde_json::to_value(&job).unwrap();
        arc.put_record(KIND_HAND_OFFS, "handoff-1", &body).unwrap();
        let task = arc.wake_task("handoff-1".into(), "Trams".into(), "Go".into(), "family", 1);
        arc.create_scheduled_task(&task).unwrap();
        for _ in 0..2 {
            let blocked = Went {
                key: "k",
                text: None,
                stopped: None,
                blocked: Some(("cyber", &[])),
                by: None,
                again: false,
            };
            went(&arc, "handoff-1", &job, blocked).unwrap();
            let kept = of(&arc, "handoff-1").unwrap();
            assert_eq!(kept.news_n, 2);
            let news = kept.news.unwrap();
            assert_eq!(news.stopped, stopped);
            let text = news.text;
            assert!(text.starts_with("It waits for a yes."), "{text}");
            assert!(text.contains("safety check blocked its turn"), "{text}");
        }
    }
}
