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
//! A reminder whose own turn is refused or keeps failing is left to the board ([`wake_lost`]). One
//! that restarts cut off wakes the agent first, and is left to the board only if that tells nobody.

use crate::heart::asks::{self, WaitsFor};
use crate::heart::cards::is_card;
use crate::heart::looks;
use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use crate::proprioception::card_words::CardDesks;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_PAUSED, TASK_WATCHING,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::turn::{TurnError, TurnOutcome};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, OsRng, Role, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, TriedModel, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::bundle::desk_roots;
use ouro_mind::now::{NEWS_PREFIX, gist};
use ouro_sense_host::host::{Ask, Host};
use ouro_sense_host::relay::About;
use ouro_sense_sdk::InboundParams;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// A job handed off, kept under the id of the scheduled task that runs it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HandOff {
    /// The session to wake: the chat the job was handed off in.
    asker: String,
    /// The `send_message` arguments that reach the person where they asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) answer_to: Option<Value>,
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
    /// The last of [`Self::said_n`] that its chat said, and not what it waited for.
    chat_n: u32,
    /// What it wrote that the asker is shown with a link's key hidden, whole: `without_keys` says
    /// it can be looked up, also once the job has written more.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hidden: Vec<String>,
    /// The tasks it scheduled: a guest's task names the chat it serves, not the job that made it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    own: Vec<String>,
    /// The approval the asker was last told it waits for, because it has no chat to be asked in.
    #[serde(skip_serializing_if = "Option::is_none")]
    needs_yes: Option<String>,
    /// How its last turn ended, until the asker has been told. One that waits for a yes has not
    /// ended.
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
    /// Another try has the result, which its asker is told apart from this one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_result: bool,
    /// The other tries at this job, once the asker was told of them together. Two are at the same
    /// work only while each has the other here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    beside: Vec<String>,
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
    /// It came while a turn ran that was then refused. It starts nothing, and the job reads it once
    /// it is told to go on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    held: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Ended {
    /// Why it stopped before it was done; `None` when it finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<String>,
    /// The model refused its turn.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    refused: bool,
    /// What a refusal left, without the job's words: who said no and why, and what was done.
    #[serde(skip_serializing_if = "String::is_empty")]
    left: String,
    /// The last thing it wrote, whole.
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct News {
    kind: Kind,
    text: String,
    /// It ended before it was done.
    #[serde(default)]
    stopped: bool,
    /// The model refused it, so its request isn't put to a model again.
    #[serde(default)]
    refused: bool,
    /// Another try isn't over yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    one_waits: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Asks,
    Quiet,
    /// It needs a yes that nobody can be asked for where it was handed off.
    Waits,
    Ended,
}

impl HandOff {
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
            refused: false,
            one_waits: false,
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
        let news = self.news.as_ref();
        let refused = news.is_some_and(|n| n.refused);
        let stopped = news.is_some_and(|n| n.stopped);
        let mut body = format!("{text}\n\n");
        if refused {
            body.push_str(&format!("The job: `{id}`\n"));
        } else {
            body.push_str(&format!(
                "The job: {}\nDone means: {}\n",
                self.job, self.done_when
            ));
        }
        if let Some(part_of) = &self.part_of {
            body.push_str(&format!("Part of: {part_of}\n"));
        }
        if let Some(words) = self.words.as_ref().filter(|_| !refused) {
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
            Kind::Waits => {
                "Tell them it needs their yes: `ouro-v2 approvals` on this machine lists what \
                 it asks for, and how to approve or deny it. It goes on by itself with the answer, \
                 and you are woken with how it ends."
                    .into()
            }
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
            Kind::Ended if refused && !stopped => {
                format!("Give them the result above, and say it hasn't been checked. {NOT_AGAIN}")
            }
            Kind::Ended if refused && self.has_result => {
                format!("Another try has its result, so this leaves nothing undone. {NOT_AGAIN}")
            }
            Kind::Ended if refused && news.is_some_and(|n| n.one_waits) => format!(
                "Hand nothing off yet: another try may still do it, and you are woken with how it \
                 ends. Tell them that. {NOT_AGAIN}"
            ),
            Kind::Ended if refused => format!(
                "Nobody is on this job now, and it doesn't start again by itself. The work still \
                 stands. Write on its card that it was refused and what comes next: another way to \
                 the same goal, or the part that needs a person, and who. Its card and its session \
                 `scheduled:{id}` show what is left. Hand the other way off as a job of its own, \
                 since this one opens with the request that was refused; `hand_off` {} still has \
                 it go on with all it has learned. Then tell them where it stands and what happens \
                 next. {NOT_AGAIN}",
                json!({"id": id, "say": "<what to do differently>"})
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

/// The one thing a refusal rules out.
pub(crate) const NOT_AGAIN: &str =
    "Only don't send the same request again, or reword it until a model says yes.";

/// How the id of every handed-off job begins.
const PREFIX: &str = "handoff-";

/// The job kept for scheduled task `id`, if it is one that was handed off.
pub(crate) fn of(arc: &ArcStore, id: &str) -> Option<HandOff> {
    let rec = arc.get_record(KIND_HAND_OFFS, id).ok()??;
    serde_json::from_value(rec.body).ok()
}

/// Whether job `id` set `task` up to go on by: a watch or a task that runs once, for no chat.
fn is_own(id: &str, job: &HandOff, task: &ScheduledTask) -> bool {
    !is_of_one(&task.id)
        && task.one_shot
        && task.target_sense.is_none()
        && (job.own.contains(&task.id)
            || task.created_by_session.as_deref().and_then(job_in) == Some(id))
}

/// The session that what tells of lost `task` comes from. A reminder a job set for a chat isn't
/// the job's to go on by, so it comes from where the first job did, and outlives a cancelled one.
pub(crate) fn notice_from(arc: &ArcStore, task: &ScheduledTask) -> Option<String> {
    let mut from = task.created_by_session.clone()?;
    let mut seen = HashSet::new();
    while task.target_sense.is_some()
        && let Some(job) = job_in(&from).filter(|id| of(arc, id).is_some())
    {
        if !seen.insert(job.to_string()) {
            return None;
        }
        from = arc.get_scheduled_task(job).ok()??.body.created_by_session?;
    }
    Some(from)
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
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
        is_own(&rec.id, &job, task).then_some((rec.id, job))
    }))
}

/// Which of `tasks` a job here set up to go on by.
pub(crate) fn owned(arc: &ArcStore, tasks: &[ScheduledTask]) -> ouro_arc::Result<HashSet<String>> {
    let mut owned = HashSet::new();
    for rec in arc.list(KIND_HAND_OFFS)? {
        let Ok(job) = serde_json::from_value::<HandOff>(rec.body) else {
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
            held: false,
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

/// Whether task `id` is a handed-off job, the wake that tells of one, or what tells of a wake that
/// was lost.
///
/// The id says so, because another machine has the wake without the record of its job.
pub(crate) fn is_of_one(id: &str) -> bool {
    let id = id.strip_prefix(super::scheduler::LOST).unwrap_or(id);
    let id = id.strip_prefix(super::scheduler::REFUSED).unwrap_or(id);
    id.strip_prefix("wake-").unwrap_or(id).starts_with(PREFIX)
}

/// Whether task `id` is a handed-off job itself. From its start to its end, questions included, it
/// has the work.
pub(crate) fn is_job(id: &str) -> bool {
    id.starts_with(PREFIX)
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

/// The tools that make a job, from a turn that would give a habit it makes `origin`. A handed-off
/// job keeps that, and every job keeps `friend`, who asked for it, by id.
struct Asked {
    origin: HabitOrigin,
    friend: Option<String>,
    store: Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
}

/// `tools`, with the jobs made through them keeping who asked.
pub(crate) fn asked_by(
    origin: Option<HabitOrigin>,
    friend: Option<String>,
    store: &Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    let Some(origin) = origin else {
        return tools;
    };
    let asked = Asked {
        origin,
        friend,
        store: Arc::clone(store),
        tools: Arc::clone(&tools),
    };
    Arc::new(CompositeTools::new(vec![Arc::new(asked), tools]))
}

impl ToolExecutor for Asked {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.tools.descriptors();
        tools.retain(|d| matches!(&*d.name, "hand_off" | "schedule_task" | "shell"));
        tools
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
        let done = self.tools.execute_cancellable(call, ctx, cancel);
        // A command that isn't watched makes no job, whatever it prints.
        if call.name == "shell" && call.input["wake_on"].as_str().is_none_or(str::is_empty) {
            return done;
        }
        let made: Value = serde_json::from_str(&done.content).unwrap_or_default();
        let handed_off = made["handed_off"].as_array().into_iter().flatten();
        for id in handed_off.clone().filter_map(Value::as_str) {
            // The job runs without it too: only who asked would be missing from its habits.
            let _ = update(&self.store, id, |job, _| {
                job.origin = Some(self.origin.clone());
                Ok(())
            });
        }
        if let Some(friend) = &self.friend {
            for id in handed_off.chain([&made["task"]["id"], &made["watch_id"]]) {
                // Without it a group can't answer for the job, and `approvals` still can.
                let _ = id.as_str().map(|id| self.store.task_asked_by(id, friend));
            }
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
        let mut job: HandOff = serde_json::from_value(rec.body)?;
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
    bundle_root: Option<&Path>,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, String> {
    ctx.needs_friend("hand_off")?;
    let given = |key: &str| text(input, key).is_some();
    match (given("job"), given("say") || given("id"), given("ask")) {
        (true, false, false) => start(store, host, bundle_root, now_ms, input, ctx),
        (false, true, false) => say(store, now_ms, input, ctx),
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
    bundle_root: Option<&Path>,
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
    let desk = bundle_root.filter(|root| desk_roots(root).iter().any(|(_, desk)| desk.is_dir()));
    let cards = desk.map(|root| {
        let named =
            CardDesks::read(root).named(&format!("{}\n{job}", part_of.unwrap_or_default()), []);
        let live = named.into_iter().filter(|id| is_card(root, id));
        live.map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ")
    });
    let placed = match cards {
        Some(cards) if !cards.is_empty() => {
            format!(" Its brief and its result name the card it is for: {cards}.")
        }
        // A guest's chat has no desk to put it on.
        Some(_) if words.is_some() && !ctx.trust.is_guest() => {
            " What they asked is on no card yet: put it on one with `task_create`, in their words, \
             then tell the job which with `id` and `say`."
                .into()
        }
        _ if part_of.is_none() => {
            " You didn't say which plan this is part of: look for one, and tell the job with `id` and \
             `say`."
                .into()
        }
        _ => String::new(),
    };
    Ok(json!({
        "handed_off": ids,
        "next": format!(
            "It works on its own now. You are woken once each when it ends, asks something or goes \
             quiet, {back}, so don't wait for it or look in on it. Tell the person you're on it.{placed}"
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

fn say(store: &ArcStore, now_ms: u64, input: &Value, ctx: &ToolContext) -> Result<Value, String> {
    let (Some(id), Some(words)) = (text(input, "id"), text(input, "say")) else {
        return Err("`id` and `say` go together: which job, and what to tell it".into());
    };
    let elsewhere = store.elsewhere();
    let chat = ouro_hands::chat_of(Some(store), ctx);
    let waits_for = asks::waits_for(store, id, now_ms).unwrap_or_default();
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
            _ if waits_for == Some(WaitsFor::Answer) => {
                "It waits for a yes. What it asks for doesn't reflect this: if this changes it, \
                 have them deny that request. It reads this once they have answered or the time \
                 for that is up."
            }
            _ if waits_for == Some(WaitsFor::Question) => {
                "It is about to ask them for a yes to something that doesn't reflect this. It \
                 reads this once they have answered or the time for that is up."
            }
            _ if waits_for == Some(WaitsFor::Call) => {
                "The call they approved runs as it was asked, before the job reads this."
            }
            _ if waits_for == Some(WaitsFor::Turn) => {
                "It has the answer it asked for, or none in time, and reads this as it goes on."
            }
            _ => "It had ended, and goes on from where it was.",
        };
        // It goes on, so its question and its silence are overtaken. A result nobody has heard
        // yet, which may be that of every try, is told here instead.
        job.question = None;
        let overtaken = job.news.take_if(|n| n.kind != Kind::Waits);
        let result = overtaken.filter(|n| n.kind == Kind::Ended);
        job.said_n += 1;
        job.chat_n = job.said_n;
        job.said.push(Said {
            n: job.said_n,
            text: words.into(),
            tried: false,
            woke: false,
            held: false,
        });
        job.wake = None;
        // What comes of it now is told afresh. One that was over goes on to something else than the
        // other tries were at.
        if job.done || job.ended.is_some() {
            job.has_result = false;
            job.beside.clear();
        }
        (job.done, job.ended) = (false, None);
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

/// What `job` leaves with its news, in case no model will tell it.
fn about(job: &ScheduledTask, stopped: bool) -> Option<About> {
    let asked_ms = job.created_at_ms?;
    Some(About {
        asked_ms,
        stopped,
        reminder: false,
    })
}

/// [`about`] for what the job in `session` writes while it is at work.
pub(crate) fn about_job_in(store: &ArcStore, session: &str) -> Option<About> {
    let job = store.get_scheduled_task(job_in(session)?).ok()??;
    about(&job.body, false)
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
    /// The model refused it.
    pub refused: Option<Refusal>,
    /// It needs a yes, and goes on after the answer.
    pub waits: bool,
    /// It is tried again.
    pub again: bool,
}

#[derive(Clone)]
pub(crate) struct Refusal {
    /// The model that the job runs on.
    pub model: String,
    /// The provider's reason, when it gave one.
    pub category: Option<String>,
    /// Every model asked, empty when that isn't known.
    pub tried: Vec<TriedModel>,
}

/// `tried` with secrets hidden in the words that came with each refusal.
pub(crate) fn redacted(mut tried: Vec<TriedModel>, redactor: &SecretRedactor) -> Vec<TriedModel> {
    for asked in &mut tried {
        asked.said = (asked.said.take()).map(|said| said.map(|words| redactor.redact(&words)));
    }
    tried
}

impl Refusal {
    /// What its asker needs to know of it, `turn` being what the refused turn saved and `unread` how
    /// many things it was told that it didn't act on. None of the job's words: they may be what was refused.
    fn left(&self, turn: &[Message], unread: usize) -> String {
        let why = match self.category.as_deref() {
            None => "Its reason isn't known here.".into(),
            Some(ModelError::UNLISTED_REFUSAL) => {
                "It gave a category that this build doesn't know.".into()
            }
            Some(ModelError::NO_CATEGORY) => "It said that none of its categories fits.".into(),
            Some(code) if ModelError::refusal(code).is_some() => "It gave no category.".into(),
            Some(category) => format!("The reason it gave is its category `{category}`."),
        };
        let tried: Vec<_> = (self.tried.iter().filter(|t| t.was_listed()))
            .map(TriedModel::describe_with_notice)
            .collect();
        let asked = match tried.is_empty() {
            true => format!(
                "Asked: `{}`, and then any model that may stand in for it.",
                self.model
            ),
            false => format!(
                "Asked, in this order and each once: {}. Nobody is left to ask.",
                tried.join("; ")
            ),
        };
        let mut left = format!("The safety check of the model's provider said no. {why} {asked}");
        let done: HashSet<&str> = (turn.iter().flat_map(|m| &m.content))
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error: false,
                    ..
                } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        let mut steps = std::collections::BTreeMap::<&str, usize>::new();
        for (id, name, _) in turn.iter().flat_map(Message::tool_uses) {
            if done.contains(id) {
                *steps.entry(name).or_default() += 1;
            }
        }
        let steps: Vec<_> = steps
            .iter()
            .map(|(name, n)| format!("`{name}` ({n})"))
            .collect();
        left.push_str(&match steps.is_empty() {
            true => " Its session shows no finished step in that turn.".into(),
            false => format!(" Finished in that turn: {}.", steps.join(", ")),
        });
        if unread > 0 {
            left.push_str(&format!(
                " What it was told and didn't act on ({unread}) is kept, and the job reads it if it \
                 is told to go on."
            ));
        }
        left
    }
}

/// Puts in the chat that `task` was to write in that the model refused its turn `key`, so somebody
/// there can hear of it. When the turn went on from a question, that is the chat `answered` it.
/// Its words are left out, since they may be what was refused. Whether it did: not when nobody
/// there can be told.
pub(super) fn tell_refused(
    host: &Host,
    arc: &ArcStore,
    redactor: &SecretRedactor,
    task: &ScheduledTask,
    answered: Option<&Ask>,
    (key, refusal): (&str, &Refusal),
    now_ms: u64,
) -> Result<bool, String> {
    let trust = resolve_task_trust(task);
    let to = match answered {
        Some(ask) => Some((&*ask.sense, &*ask.conversation)),
        None => super::scheduler::reminder_target(task).filter(|_| !is_of_one(&task.id)),
    };
    let Some((sense, chat)) = to else {
        return Ok(false);
    };
    let to = json!({"sense": sense, "conversation_id": chat});
    let from = format!("scheduled:{}", task.id);
    let Some((sense, asked)) = who_asked(host, &from, Some(&to), trust) else {
        return Ok(false);
    };
    let history = saved_history(arc, &from);
    let turn = crate::resume::span(&history, key)
        .map(|(start, _, end)| &history[start..end])
        .unwrap_or_default();
    let set_up = (task.created_at_ms).map_or_else(String::new, |at| {
        format!(", set up at {},", ouro_arc::format_iso8601_utc(at))
    });
    let (what, told) = match answered {
        Some(ask) => (
            format!(
                "A job of yours{set_up} needed a yes from this chat (request {}), and went on once it \
                 was answered or its time ran out. Then a turn of it was refused, and it went no \
                 further.",
                ask.number
            ),
            "Whoever answered may think that it is done. Tell",
        ),
        None => (
            format!("A reminder of yours that was to write in this chat{set_up} was refused."),
            "Nothing it wrote here is confirmed as delivered. If they wait for it or would \
             miss it, tell",
        ),
    };
    let text = format!(
        "{what} This was so at {}.\n\
         {} Such a refusal can be a mistake.\n\
         What it was for isn't repeated here, since that may be what was refused. \
         `list_scheduled_tasks` shows it when you give it the id `{}`, if this chat may see it.\n\
         {told} them here, in your own words, that it was blocked and what you do instead. \
         {NOT_AGAIN}",
        ouro_arc::format_iso8601_utc(now_ms),
        refusal.left(turn, 0),
        task.id,
    );
    let key = format!("refused:{}", answered.map_or(key, |ask| &ask.checkpoint_id));
    let about = task.created_at_ms.map(|asked_ms| About {
        asked_ms,
        stopped: answered.is_some(),
        reminder: answered.is_none(),
    });
    let text = redactor.redact(&text);
    host.put_in_chat(&sense, &asked, (&from, trust), about, &key, &text)?;
    Ok(true)
}

/// `read` is the job as it was when the turn's prompt was written.
pub(crate) fn went(arc: &ArcStore, id: &str, read: &HandOff, went: Went<'_>) -> Result<(), String> {
    let session = format!("scheduled:{id}");
    let seen = arc
        .session_history_generation(&session)
        .map_err(|e| e.to_string())?;
    let history = saved_history(arc, &session);
    let (whole, turn) = crate::resume::span(&history, went.key)
        .map(|(start, latest, end)| (&history[start..end], &history[latest..end]))
        .unwrap_or_default();
    update(arc, id, |job, _| {
        job.seen = seen;
        if went.again {
            job.stuck = went.stopped;
            return Ok(());
        }
        job.stuck = None;
        // A turn picked up after a restart may never have shown it what it was told since, so only
        // what its history shows is dropped, and the rest starts it again.
        job.said.retain(|s| heard(&history, id, s.n) != Some(true));
        if went.waits {
            // The turn that goes on after the answer reads the rest, and says how it ends.
            return Ok(());
        }
        let mut stopped = went.stopped;
        let known = read.said.last().map_or(0, |s| s.n);
        // Words that came later start it again anyway, and these go with them. After a refusal only
        // what it is told from now on does, and what its history never showed is kept for then.
        if went.refused.is_some() {
            job.said
                .retain(|s| s.n > known || heard(&history, id, s.n).is_none());
            for said in &mut job.said {
                said.held = true;
            }
        } else if job.said.last().is_none_or(|s| s.n <= known) {
            // Otherwise words start it again once, and never one that can't get on.
            let give_up = stopped.is_some() || job.said.iter().all(|s| s.tried);
            let lost = give_up.then(|| std::mem::take(&mut job.said));
            if let Some(lost) = lost.filter(|l| !l.is_empty()) {
                let why = stopped.get_or_insert_with(|| "its turn ended before it began".into());
                for said in lost {
                    why.push_str(&format!("; it didn't get to \"{}\"", said.text));
                }
            }
        }
        for said in job.said.iter_mut().filter(|s| s.n <= known) {
            said.tried = true;
        }
        job.ended = Some(Ended {
            refused: went.refused.is_some(),
            left: (went.refused.as_ref())
                .map(|refusal| refusal.left(whole, job.said.len()))
                .unwrap_or_default(),
            ..ending(turn, went.text, stopped)
        });
        Ok(())
    })
}

/// Whether the turn with this key did the work of job `id` since `began_ms`, and wasn't started by
/// somebody who wrote in its session.
fn is_own_turn(key: &str, id: &str, began_ms: u64) -> bool {
    asks::goes_on(Some(key)) || is_run(key, id, began_ms)
}

/// Whether the scheduler started the turn with this key for job `id` since `began_ms`.
fn is_run(key: &str, id: &str, began_ms: u64) -> bool {
    let due = key
        .strip_prefix("scheduled:")
        .and_then(|key| key.strip_prefix(id)?.strip_prefix(':')?.parse().ok());
    due.is_some_and(|due: u64| due >= began_ms)
}

/// The last turn of job `id` in `history` since `began_ms`.
fn own_turn<'h>(history: &'h [Message], id: &str, began_ms: u64) -> &'h [Message] {
    let mut keys = history.iter().filter_map(crate::resume::turn_key);
    let Some(first) = keys.find(|key| is_run(key, id, began_ms)) else {
        return &[];
    };
    let last = keys.rfind(|key| is_own_turn(key, id, began_ms));
    crate::resume::span(history, last.unwrap_or(first))
        .map(|(start, _, end)| &history[start..end])
        .unwrap_or_default()
}

/// Whether the last turn of handed-off job `id` came to its end, or the job did with nothing else
/// started in its session since.
pub(super) fn finished(arc: &ArcStore, id: &str) -> bool {
    let history = saved_history(arc, &format!("scheduled:{id}"));
    of(arc, id).is_some_and(|job| {
        let refused = job.ended.as_ref().is_some_and(|e| e.refused);
        // One that goes on after an answer belongs to whoever started the turn that asked.
        let mut started = history.iter().rev().filter_map(crate::resume::turn_key);
        let last = started.find(|key| !asks::goes_on(Some(key)));
        let own = last.is_some_and(|key| is_run(key, id, job.began_ms));
        let turn = own_turn(&history, id, job.began_ms);
        own && (job.done || refused) || ouro_core::turn::finished_reply(turn).is_some()
    })
}

/// Keeps that nothing more is tried for job `id` after an answer, and `why`. Whether its asker is
/// told of that: not for one that wasn't handed off, or that they were told is over.
pub(super) fn gave_up(arc: &ArcStore, id: &str, why: &str) -> Result<bool, String> {
    if of(arc, id).is_none() {
        return Ok(false);
    }
    let history = saved_history(arc, &format!("scheduled:{id}"));
    update(arc, id, |job, _| {
        if !job.done && job.ended.is_none() {
            let turn = own_turn(&history, id, job.began_ms);
            job.ended = Some(ending(turn, None, Some(why.into())));
        }
        Ok(!job.done)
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
        refused: false,
        left: String::new(),
        text,
    }
}

/// A job as one pass of the scan reads and changes it.
struct Row {
    id: String,
    generation: u64,
    kept: HandOff,
    job: HandOff,
    task: Option<Record<ScheduledTask>>,
    /// It waits for a person to answer, which may take until the time for that is up.
    awaits_yes: bool,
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
                && self.job.said.iter().all(|s| s.held)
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
        let job: HandOff = match serde_json::from_value(rec.body) {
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
            awaits_yes: false,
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
        // One that waits for a yes holds up no other, and is told of by itself once it is over.
        if !tries
            .iter()
            .all(|i| rows[*i].is_over() || rows[*i].awaits_yes)
        {
            continue;
        }
        let over = tries.iter().filter(|i| rows[**i].is_over()).count();
        let ended = |row: &Row| {
            if !row.is_over() {
                return "It waits for a yes. You are woken with how it ends.".to_string();
            }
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
                let how_many = match tries.len() {
                    all if all == over => format!("All {all} tries are over."),
                    all => format!("{over} of {all} tries are over."),
                };
                format!("{how_many}\n\n{}", each.join("\n\n"))
            }
        };
        let ends = tries.iter().filter_map(|i| rows[*i].job.ended.as_ref());
        let refused = ends.clone().any(|e| e.refused);
        // One result is enough for the work to be done.
        let stopped = !ends.clone().any(|e| e.stopped.is_none());
        if tries.len() > 1 {
            let all: Vec<String> = tries.iter().map(|i| rows[*i].id.clone()).collect();
            for i in &tries {
                let others = all.iter().filter(|id| **id != rows[*i].id);
                rows[*i].job.beside = others.cloned().collect();
            }
        }
        let (id, beside) = (rows[at].id.clone(), rows[at].job.beside.clone());
        let same_work = |r: &Row| beside.contains(&r.id) && r.job.beside.contains(&id);
        let others = || rows.iter().filter(|r| same_work(r));
        let one_waits = others().any(|r| !r.is_over());
        // One that ended in the same moment may not have been told of yet.
        let result = |r: &Row| r.job.ended.as_ref().is_some_and(|e| e.stopped.is_none());
        rows[at].job.has_result |= others().any(|r| r.is_over() && result(r));
        rows[at].job.tell(Kind::Ended, text);
        if let Some(news) = &mut rows[at].job.news {
            (news.stopped, news.refused) = (stopped, refused);
            news.one_waits = one_waits;
        }
        for row in rows.iter_mut().filter(|r| same_work(r)) {
            row.job.has_result |= !stopped;
        }
        for i in tries {
            rows[i].job.group = None;
            if !rows[i].is_over() {
                continue;
            }
            let ended = rows[i].job.ended.clone();
            if let Some(ended) = ended.filter(|e| e.stopped.is_some()) {
                rows[i].job.keep_hidden(&ended.text);
            }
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
    if ended.refused {
        return format!(
            "It stopped early: the model refused its turn. {}",
            ended.left
        )
        .trim_end()
        .into();
    }
    match (&ended.stopped, text.is_empty()) {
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
    let ended = !matches!(task.status.as_str(), "active" | "running") && job.began_ms > 0;
    // A turn of its own for what it was told would leave the call it asks about behind, and the yes
    // would have nothing to run. The turn that goes on after the answer reads it.
    let waits_for = match ended && (!job.said.is_empty() || job.ended.is_none()) {
        // With no word yet of how it ended, it may have gone on after one question to the next.
        true => asks::waits_for(arc, &row.id, now_ms)?,
        false => None,
    };
    // One that goes on after an answer says itself how it ends.
    let goes_on = ended && goes_on(arc, &session);
    let asks = goes_on || waits_for.is_some();
    row.awaits_yes = !goes_on && waits_for >= Some(WaitsFor::Question);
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
        _ if asks => {
            let open = asks::unasked(arc, &row.id, now_ms)?;
            if open.is_none() {
                // They answered before the asker heard of it.
                job.news.take_if(|n| n.kind == Kind::Waits);
            }
            if let Some(cp) = open.filter(|cp| job.needs_yes.as_ref() != Some(&cp.id)) {
                let tool = redactor.redact(&cp.tool_call.name);
                let left = cp.expires_at_ms.saturating_sub(now_ms).div_ceil(60_000);
                let text = format!(
                    "It waits for approval to run `{tool}` within {left} min, and nobody can be \
                     asked for that where it was handed off. Without a yes it stops."
                );
                job.needs_yes = Some(cp.id);
                job.tell(Kind::Waits, text);
            }
        }
        _ if job.began_ms == 0 || job.said.iter().any(|s| !s.held) => {
            starts = true;
            task.status = "active".into();
            task.enabled = true;
            // Each stretch of work has a due time of its own, which is what names its turn.
            let after_last = task.last_run_ms.map_or(0, |at| at + 1);
            task.next_run_ms = Some(now_ms.max(after_last));
            (job.began_ms, job.moved_ms) = (now_ms.max(1), now_ms);
            (job.quiet, job.stuck, job.ended, job.needs_yes) = (false, None, None, None);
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
            // It waited for a yes and nothing kept how it went on, or a build that doesn't keep
            // that ran it. The store keeps every one-time task that didn't complete as failed, one
            // that stopped to ask among them.
            let history = saved_history(arc, &session);
            let turn = own_turn(&history, &row.id, job.began_ms);
            let why = match status {
                "failed" if ouro_core::turn::finished_reply(turn).is_some() => None,
                "failed"
                    if asks::ran_out(arc, &row.id, job.began_ms, job.needs_yes.as_deref())? =>
                {
                    Some("the time for a yes ran out before what it asked for could run")
                }
                "failed" if job.needs_yes.is_some() => {
                    Some("it went on after they had answered, and that turn failed")
                }
                "failed" => Some("its turn failed"),
                _ => None,
            };
            job.ended = Some(ending(turn, None, why.map(Into::into)));
            // It may have set something up to go on by before it stopped.
            if waits(arc, &row.id, job)? {
                task.status = TASK_WATCHING.into();
                task.enabled = true;
            }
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
        Kind::Waits => "A job you handed off waits for a yes",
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
        let about = about(&task.body, news.kind == Kind::Ended && news.stopped);
        if let Err(e) = host.put_in_chat(sense, asked, (&from, trust), about, &key, &text) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
            return Ok(());
        }
        row.job.told();
        return save(arc, &[row], None);
    }
    let mut wake = arc.wake_task(
        format!("wake-{}-{}", row.id, row.job.news_n),
        match news.refused {
            // The title is the start of the job.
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
    }
    row.job.wake = Some(Wake {
        id: wake.id.clone(),
        kind: news.kind,
        stopped: news.stopped,
        // With a result, or with one to come, the reminder says more than the job's session.
        refused: news.refused && news.stopped && !news.one_waits && !row.job.has_result,
        lost_ms: 0,
    });
    row.job.told();
    save(arc, &[row], Some(&wake))?;
    scan.fired.push(wake.id);
    Ok(())
}

/// Whether `id` is the reminder of a handed-off job, or what tells of a lost one, whose job is known
/// here. If nobody hears it, [`wake_lost`] leaves it to the board. Another machine that took it over
/// has no board for it.
pub(crate) fn goes_on_board(arc: &ArcStore, id: &str) -> bool {
    job_of_wake(id).is_some_and(|(_, job)| {
        let task = arc.get_scheduled_task(job).ok().flatten();
        let here = |t: ScheduledTask| !arc.elsewhere()(t.machine_id.as_deref());
        of(arc, job).is_some() && task.is_some_and(|t| here(t.body))
    })
}

/// The reminder `id` is or tells of, and the job it is about.
fn job_of_wake(id: &str) -> Option<(&str, &str)> {
    // What tells of a lost reminder has its id, and when that was.
    let wake = id
        .strip_prefix(super::scheduler::LOST)
        .and_then(|rest| rest.rsplit_once('-'))
        .map_or(id, |(wake, _)| wake);
    let (job, _) = wake.strip_prefix("wake-")?.rsplit_once('-')?;
    Some((wake, job))
}

/// Reminder `wake_id`, or what tells that it was lost, won't run again and told nobody, which the
/// board then shows. Kept before it is settled, so a restart between the two loses nothing. A
/// reminder of anything but a handed-off job is left as it is.
pub(crate) fn wake_lost(arc: &ArcStore, wake_id: &str, now_ms: u64) -> Result<(), String> {
    let Some((wake_id, id)) = job_of_wake(wake_id) else {
        return Ok(());
    };
    let job = arc.get_record(KIND_HAND_OFFS, id);
    if job.map_err(|e| e.to_string())?.is_none() {
        return Ok(());
    }
    update(arc, id, |job, _| {
        if let Some(wake) = job.wake.as_mut().filter(|w| w.id == wake_id) {
            wake.lost_ms = now_ms.max(1);
        }
        Ok(())
    })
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
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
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
pub(super) fn answered(history: &[Message], head: &str) -> Option<bool> {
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

/// A turn that runs, for the jobs of its chat.
struct RunningTurn {
    turn: CancelToken,
    trust: Trust,
    /// It goes on after an answer to what it asked, or after the time for one.
    goes_on: bool,
    /// What one that [heeds its chat](InTurn::heeds_its_chat) has read.
    heeds: Option<Arc<AtomicU64>>,
}

type Running = HashMap<(PathBuf, String), Vec<RunningTurn>>;

/// The turns running in this process, by their bundle's database and session.
fn running_turns() -> MutexGuard<'static, Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn runs in `session` that may hear what a job with `trust` says. One left behind for
/// dead may never return, so it hears nothing.
pub(super) fn turn_that_may_hear(arc: &ArcStore, session: &str, trust: Trust) -> bool {
    runs(arc, session, |turn| turn.trust >= trust)
}

/// Whether a turn that goes on after an answer runs in `session`.
fn goes_on(arc: &ArcStore, session: &str) -> bool {
    runs(arc, session, |turn| turn.goes_on)
}

/// Whether a turn like this runs in `session`, leaving out one left behind for dead.
fn runs(arc: &ArcStore, session: &str, like: impl Fn(&RunningTurn) -> bool) -> bool {
    running_turns()
        .get(&turn_key(arc, session))
        .is_some_and(|turns| turns.iter().any(|t| like(t) && !t.turn.is_abandoned()))
}

/// A running turn's hold on the news of the jobs its chat handed off, on what its slow looks
/// found ([`looks`]), and on what its own job is told, until it is dropped.
pub(crate) struct InTurn<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    turn: CancelToken,
    trust: Trust,
    /// The key of the message it answers.
    answers: Option<String>,
    goes_on: bool,
    /// What its own job had been told ([`told`]) when the turn last read the news.
    read: Arc<AtomicU64>,
}

impl<'a> InTurn<'a> {
    pub(crate) fn begin(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        turn: &CancelToken,
        trust: Trust,
        answers: Option<&str>,
        goes_on: bool,
    ) -> Self {
        let key = turn_key(arc, session);
        let running = RunningTurn {
            turn: turn.clone(),
            trust,
            goes_on,
            heeds: None,
        };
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
            answers: answers.map(Into::into),
            goes_on,
            read: Arc::default(),
        }
    }

    /// Has a job's turn read what its chat told it, or that it was cancelled, before the next call
    /// that changes something. It never waits for the chat.
    pub(crate) fn heeds_its_chat(&self, cancel: &CancelToken) {
        if let Some(id) = self.key.1.strip_prefix("scheduled:") {
            if let Some(turn) = (running_turns().get_mut(&self.key))
                .and_then(|turns| turns.iter_mut().find(|t| t.turn.shares_mailbox(&self.turn)))
            {
                turn.heeds = Some(Arc::clone(&self.read));
            }
            let read = Arc::clone(&self.read);
            heeds(self.arc, id, cancel, move |job, task| {
                told(job, task) != read.load(Ordering::SeqCst)
            });
        }
    }

    /// [`Self::heeds_its_chat`] for a job that goes on from `history` after a yes. What it was told
    /// while it waited is read before the calls that came with the one the yes allowed.
    pub(crate) fn heeds_its_chat_again(&self, history: &[Message], cancel: &CancelToken) {
        if let Some(id) = self.key.1.strip_prefix("scheduled:")
            && !self.news(history).is_empty()
        {
            let read = self.read.load(Ordering::SeqCst);
            let read = of(self.arc, id).map_or(u64::MAX, |job| unread(&job, id, read, history));
            self.read.store(read, Ordering::SeqCst);
        }
        self.heeds_its_chat(cancel);
    }

    /// The news held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        // First, so that words which come meanwhile count as unread.
        if let Some(id) = self.key.1.strip_prefix("scheduled:")
            && let (Some(job), Ok(Some(task))) = (of(self.arc, id), self.arc.get_scheduled_task(id))
        {
            self.read.store(told(&job, &task.body), Ordering::SeqCst);
        }
        let mut news = news(self.arc, &self.key.1, self.trust, history);
        news.extend(looks::news(self.arc, &self.key.1, self.trust, history));
        news.iter().map(|text| self.redactor.redact(text)).collect()
    }

    /// Ends the hold. When the turn finished its work, what the model answered after is told; the
    /// rest is told by the next scan. `outcome` is how the turn ended, if it did.
    pub(crate) fn end(
        self,
        history: &[Message],
        outcome: Result<&TurnOutcome, &TurnError>,
        (model, cancel): (&str, &CancelToken),
        now_ms: u64,
    ) {
        let session = &self.key.1;
        let refusal = match outcome {
            Err(TurnError::Model(ModelError::Refused(why))) => Some(Refusal {
                model: model.into(),
                category: ModelError::refusal_category(why).map(Into::into),
                tried: redacted(crate::models_tried(cancel, model, why), self.redactor),
            }),
            _ => None,
        };
        let refused = refusal.is_some();
        let outcome = outcome.ok().filter(|o| crate::answered_or_waits(o));
        if outcome.is_none() && !refused {
            return;
        }
        if let Some(id) = session.strip_prefix("scheduled:") {
            // Any other turn in its session, one somebody wrote there, isn't the job's end.
            let own = |key: &String| {
                of(self.arc, id).is_some_and(|job| is_own_turn(key, id, job.began_ms))
            };
            let goes_on = self.goes_on && self.answers.as_ref().is_some_and(own);
            let ended = match outcome {
                Some(TurnOutcome::Completed { text, .. }) if goes_on => {
                    Some(ending(history, Some(&self.redactor.redact(text)), None))
                }
                // Its chat's model is never shown the request again.
                None if goes_on => Some(Ended {
                    refused: true,
                    ..ending(history, None, Some("the model refused its turn".into()))
                }),
                _ => None,
            };
            // One it asked in another turn since may still be open.
            let ended = ended.filter(|_| !asks::is_open(self.arc, id, now_ms));
            settle_own(self.arc, id, history, ended, refusal.as_ref());
        }
        if !refused {
            settle(self.arc, session, self.trust, history);
            looks::settle(self.arc, session, self.trust, history);
        }
    }
}

impl Drop for InTurn<'_> {
    fn drop(&mut self) {
        let mut running = running_turns();
        if let Some(turns) = running.get_mut(&self.key) {
            turns.retain(|t| !t.turn.shares_mailbox(&self.turn));
            if turns.is_empty() {
                running.remove(&self.key);
            }
        }
    }
}

/// Changes when `job` is told something or is cancelled.
fn told(job: &HandOff, task: &ScheduledTask) -> u64 {
    u64::from(job.said_n) << 1 | u64::from(task.status == "cancelled")
}

/// Set in what a turn has read ([`told`]) while it has news to read that isn't its chat's.
const NEWS_WAITS: u64 = 1 << 63;

/// What the turn of `job` has read when something waits to be read and `read` is all it was told.
/// It is never equal to `read`, so the turn stops before a change. Its sub-agents stop too only when
/// its chat spoke or cancelled it, which is `u64::MAX`.
fn unread(job: &HandOff, id: &str, read: u64, history: &[Message]) -> u64 {
    let mut said = job.said.iter().filter(|s| !s.woke);
    if read & 1 == 1 || said.any(|s| heard(history, id, s.n).is_none()) {
        u64::MAX
    } else {
        read | NEWS_WAITS
    }
}

/// Whether the chat of `job` said something, or cancelled it, after the job had read as far as
/// `read` ([`told`]). What it waited for can wake it meanwhile, which says nothing against the work
/// of its sub-agents.
fn chat_spoke(job: &HandOff, task: &ScheduledTask, read: u64) -> bool {
    if read == u64::MAX {
        return true;
    }
    let read = read & !NEWS_WAITS;
    let later = |n: u32| u64::from(n) > read >> 1;
    // An older version doesn't note `chat_n`, but keeps what was said until the job has answered.
    later(job.chat_n)
        || job.said.iter().any(|s| !s.woke && later(s.n))
        || told(job, task) & 1 != read & 1
}

/// Has a sub-agent started from `session` heed the job's chat as the job's own turn does. It never
/// sees what the chat says from then on, so after that it changes nothing more. Answers with how
/// much the job had read, for [`sub_agent_heeds_again`].
pub(crate) fn sub_agent_heeds(arc: &ArcStore, session: &str, cancel: &CancelToken) -> Option<u64> {
    let id = job_in(session)?;
    let key = turn_key(arc, &format!("scheduled:{id}"));
    let its_job = running_turns().get(&key).and_then(|turns| {
        let mut live = turns.iter().rev().filter(|t| !t.turn.is_abandoned());
        live.find_map(|t| t.heeds.clone())
    });
    let read = its_job?.load(Ordering::SeqCst);
    sub_agent_heeds_again(arc, session, read, cancel);
    Some(read)
}

/// The same for one that goes on after a restart, whose job had read `read` when it started it.
pub(crate) fn sub_agent_heeds_again(
    arc: &ArcStore,
    session: &str,
    read: u64,
    cancel: &CancelToken,
) {
    if let Some(id) = job_in(session) {
        heeds(arc, id, cancel, move |job, task| {
            chat_spoke(job, task, read)
        });
    }
}

/// Has the turn of `cancel` stop before a change while `unread` says so of job `id`.
fn heeds(
    arc: &ArcStore,
    id: &str,
    cancel: &CancelToken,
    unread: impl Fn(&HandOff, &ScheduledTask) -> bool + Send + Sync + 'static,
) {
    if !is_job(id) {
        return;
    }
    let (arc, id) = (arc.clone(), id.to_owned());
    cancel.before_changes(move || match (of(&arc, &id), arc.get_scheduled_task(&id)) {
        (Some(job), Ok(Some(task))) => unread(&job, &task.body),
        _ => false,
    });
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

/// Drops what job `id` was told and has answered after, and keeps that a turn which went on after
/// a yes finished: its task still has the outcome of the turn that stopped to ask. `ended` is how,
/// `None` when the turn didn't finish, and `refusal` who refused it.
fn settle_own(
    arc: &ArcStore,
    id: &str,
    history: &[Message],
    ended: Option<Ended>,
    refusal: Option<&Refusal>,
) {
    let Some(job) = of(arc, id) else { return };
    if job.said.is_empty() && (ended.is_none() || job.done || job.ended.is_some()) {
        return;
    }
    // Unsaved, it is told again: twice rather than never.
    let _ = update(arc, id, |job, task| {
        job.said.retain(|s| heard(history, id, s.n) != Some(true));
        // One that runs as its own task says how it went to `went`.
        let runs = matches!(task.status.as_str(), "active" | "running");
        if !runs && !job.done && job.ended.is_none() {
            job.ended = ended;
            if let (Some(ended), Some(refusal)) = (&mut job.ended, refusal) {
                // As in [`went`]: only what it is told from now on starts it again.
                for said in &mut job.said {
                    said.held = true;
                }
                let turn = own_turn(history, id, job.began_ms);
                ended.left = refusal.left(turn, job.said.len());
            }
        }
        Ok(())
    });
}

/// Marks what the model of a turn that finished in `session` answered after as told.
fn settle(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) {
    // Unsaved, it is told again: twice rather than never.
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
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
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
        let older = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Friend,
            None,
            false,
        );
        let newer = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Family,
            None,
            false,
        );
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
        let older = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Family,
            None,
            false,
        );
        let newer = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Friend,
            None,
            false,
        );
        let another = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Friend,
            None,
            false,
        );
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
        let older = InTurn::begin(&arc, &redactor, "chat", &stuck, Trust::Family, None, false);
        stuck.abandon();
        assert!(!turn_that_may_hear(&arc, "chat", Trust::Friend));
        let newer = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Friend,
            None,
            false,
        );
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
            awaits_yes: false,
        };
        let older = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Family,
            None,
            false,
        );
        let newer = InTurn::begin(
            &arc,
            &redactor,
            "chat",
            &CancelToken::new(),
            Trust::Family,
            None,
            false,
        );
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
mod tests {
    use super::{
        ArcStore, KIND_HAND_OFFS, finished, is_of_one, of, say, sub_agent_heeds_again, unread,
        update, woke,
    };
    use ouro_core::{CancelToken, Message, ToolContext, Trust};
    use serde_json::json;

    #[test]
    fn what_tells_of_a_jobs_lost_wake_is_as_private_as_the_job() {
        for id in [
            "handoff-1",
            "wake-handoff-1-1",
            "cut-off-wake-handoff-1-1-5",
            "cut-off-refused-wake-handoff-1-1-5",
        ] {
            assert!(is_of_one(id), "{id}");
        }
        assert!(!is_of_one("cut-off-rem-1-5"));
    }

    /// Somebody can write in the session of a job that is over, and that turn can ask for a yes too.
    #[test]
    fn a_job_that_is_over_ends_only_its_own_turns() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let id = "handoff-1";
        let job = json!({"began_ms": 5, "done": true});
        arc.put_record(KIND_HAND_OFFS, id, &job).unwrap();
        let own = "scheduled:handoff-1:5";
        for (seen, (keys, over)) in [
            (&[own][..], true),
            (&[own, "asks_owed:1:2"], true),
            (&[own, "teams:msg-7"], false),
            (&[own, "teams:msg-7", "asks_owed:1:2"], false),
        ]
        .into_iter()
        .enumerate()
        {
            let history = keys.iter().map(|key| {
                let mut opening = Message::user_text("Book the table.");
                opening.id = Some(format!("{}{key}", ouro_core::effort::TURN_MARK));
                opening
            });
            let history: Vec<Message> = history.collect();
            let history = serde_json::to_string(&history).unwrap();
            arc.put_session_history_blob_cas("scheduled:handoff-1", &history, seen as u64)
                .unwrap();
            assert_eq!(finished(&arc, id), over, "{keys:?}");
        }
    }

    #[test]
    fn a_sub_agent_works_on_when_its_jobs_own_watch_wakes_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let (id, session) = ("handoff-1", "scheduled:handoff-1");
        let task = |id: &str, by: &str| {
            let task = json!({
                "id": id, "title": "t", "prompt": "p", "schedule": "in 1h", "enabled": true,
                "one_shot": true, "status": "running", "created_by_session": by, "trust": "family",
            });
            serde_json::from_value::<ouro_arc::ScheduledTask>(task).unwrap()
        };
        arc.create_scheduled_task(&task(id, "teams:club")).unwrap();
        // It had been told two things when it started the sub-agent, and had read both.
        let job = json!({"began_ms": 5, "said_n": 2, "chat_n": 2});
        arc.put_record(KIND_HAND_OFFS, id, &job).unwrap();
        let sub_agent = |read| {
            let cancel = CancelToken::new();
            sub_agent_heeds_again(&arc, session, read, &cancel);
            cancel
        };
        let works = sub_agent(2 << 1);
        assert!(!works.has_unread_words());
        let watch = task("watch-1", session);
        assert!(woke(&arc, &watch, "the build ended").unwrap().is_some());
        assert!(!works.has_unread_words(), "its chat said nothing");

        // The same when the job goes on after a yes and hasn't read yet why it was woken.
        let (read, job) = (3 << 1, of(&arc, id).unwrap());
        let after_a_yes = unread(&job, id, read, &[]);
        assert_ne!(after_a_yes, read, "the job itself reads it first");
        let started_then = sub_agent(after_a_yes);
        assert!(!started_then.has_unread_words());

        let chat = ToolContext {
            bundle_id: "b".into(),
            session_id: "teams:club".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        say(&arc, 9, &json!({"id": id, "say": "leave the file"}), &chat).unwrap();
        assert!(works.has_unread_words() && started_then.has_unread_words());
        let job = of(&arc, id).unwrap();
        assert_eq!(unread(&job, id, 4 << 1, &[]), u64::MAX);

        // As an older version leaves it, which the sub-agent goes on after.
        let old = update(&arc, id, |job, _| {
            job.chat_n = 0;
            Ok(())
        });
        old.unwrap();
        assert!(sub_agent(2 << 1).has_unread_words());
    }
}
