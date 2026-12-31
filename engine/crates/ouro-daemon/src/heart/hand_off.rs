//! Handed-off jobs: `hand_off` moves a long job out of the chat that was asked for it, and that
//! chat is woken when the job ends, asks something or goes quiet, once for each.
//!
//! A job is a one-shot scheduled task with no chat of its own to reach, so it runs in session
//! `scheduled:<id>` with the trust it was handed off with, survives a restart and leaves receipts
//! like any other. What it is for and what the asker hasn't heard yet is a [`HandOff`] record kept
//! under the same id. The [`scan`] that reads job monitors reads these too, with no model turn: it
//! starts a job, gives one that ended an answer that came late, and makes the wake, a reminder that
//! is done once it reached the person. While a turn of the asking chat runs, that turn is told
//! instead ([`InTurn`]) and no other starts.

use crate::hands::tools::child_registry::{ChildRegistry, Untold};
use crate::heart::asks::{self, WaitsFor};
use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_WATCHING,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::turn::TurnOutcome;
use ouro_core::{
    ContentBlock, Message, OsRng, Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::now::{NEWS_PREFIX, gist};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// A job handed off, kept under the id of the scheduled task that runs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HandOff {
    /// The session to wake: the chat the job was handed off in.
    asker: String,
    /// The key of the side turn that handed it off, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) beside: Option<String>,
    /// The `send_message` arguments that reach the person where they asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) answer_to: Option<Value>,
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
    /// The approval the asker was last told it waits for, because it has no chat to be asked in.
    #[serde(skip_serializing_if = "Option::is_none")]
    asked: Option<String>,
    /// How its last turn ended, until the asker has been told. One that waits for a yes has not
    /// ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<Ended>,
    /// What the asker hasn't been told yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    news: Option<News>,
    /// The number of the newest piece of news.
    news_n: u32,
    /// The person told the agent to wait, so it does nothing until it is let go on or dropped.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) held: bool,
    /// Nothing is left to do or tell, unless it is told to go on.
    pub(crate) done: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Said {
    n: u32,
    text: String,
    /// A turn whose prompt held it has ended without its history showing it.
    #[serde(default)]
    tried: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Ended {
    /// Why it stopped before it was done; `None` when it finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<String>,
    /// The last thing it wrote, whole.
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct News {
    kind: Kind,
    text: String,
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

fn write_to(to: &Value) -> String {
    format!("Write to them with `send_message` and exactly these arguments, plus `text`: {to}\n")
}

fn no_chat(session: &str) -> String {
    format!(
        "It was handed off in session `{session}`, which has no chat to answer in. If someone \
         waits for this, `send_message` it to them where they talk with you.\n"
    )
}

/// Has the scheduler check that `wake` wrote to the chat these `send_message` arguments name.
fn aim(wake: &mut ScheduledTask, to: &Value) {
    wake.target_sense = text(to, "sense").map(Into::into);
    wake.target_conversation_id = text(to, "conversation_id").map(Into::into);
}

impl HandOff {
    fn tell(&mut self, kind: Kind, mut text: String) {
        // It wrote what this quotes for itself; what it asks or finishes with is for the chat.
        if kind == Kind::Quiet {
            self.keep_hidden(&text);
            text = without_keys(&text);
        }
        self.news_n += 1;
        self.news = Some(News { kind, text });
    }

    /// Keeps `text`, which the asker is shown by `without_keys`, if that hides part of it.
    fn keep_hidden(&mut self, text: &str) {
        let text = text.trim();
        if ouro_core::redact::hide_link_keys(text) != text && !self.hidden.iter().any(|t| t == text)
        {
            self.hidden.push(text.into());
        }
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
        let mut body = format!("{text}\n\nThe job: {}\n", self.job);
        body.push_str(&format!("Done means: {}\n", self.done_when));
        if let Some(part_of) = &self.part_of {
            body.push_str(&format!("Part of: {part_of}\n"));
        }
        if let Some(words) = &self.words {
            body.push_str(&format!("What they asked, in their words:\n{words}\n"));
        }
        body.push_str(&match &self.answer_to {
            Some(to) => write_to(to),
            None => no_chat(&self.asker),
        });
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
            Kind::Quiet if self.held => {
                "Ask them whether it should carry on or be dropped. In their chat, your turn does \
                 either with `paused_work`."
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
        let said = self
            .said
            .iter()
            .map(|s| format!("{}\n{}\n", mark(id, s.n), s.text));
        format!(
            "You have worked on this job before, in this same session: go on from there. Since \
             then the conversation it came from told you:\n{}",
            said.collect::<String>()
        )
    }
}

/// How the id of every handed-off job begins.
const PREFIX: &str = "handoff-";

/// The job kept for scheduled task `id`, if it is one that was handed off.
pub(crate) fn of(arc: &ArcStore, id: &str) -> Option<HandOff> {
    let rec = arc.get_record(KIND_HAND_OFFS, id).ok()??;
    serde_json::from_value(rec.body).ok()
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

/// Whether a turn with `trust` may see `task`: a handed-off job and its wake, only with the trust
/// it was handed off with.
pub(crate) fn is_shown(task: &ScheduledTask, trust: Trust) -> bool {
    resolve_task_trust(task) <= trust || !is_of_one(&task.id)
}

/// Whether scheduled task `id` stays with the machine it was made on: a watch, whose job runs
/// there, or a handed-off job, which only that machine tells the asker of.
pub(crate) fn stays(arc: &ArcStore, id: &str) -> bool {
    monitors::of(arc, id).is_some() || of(arc, id).is_some()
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

/// The `hand_off` tool: hands a job off, says something to one, or asks from inside one.
pub(crate) fn call(
    store: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, String> {
    ctx.needs_friend("hand_off")?;
    let given = |key: &str| text(input, key).is_some();
    match (given("job"), given("say") || given("id"), given("ask")) {
        (true, false, false) => start(store, now_ms, input, ctx),
        (false, true, false) => say(store, now_ms, input, ctx),
        (false, false, true) => ask(store, redactor, input, ctx),
        _ => Err(
            "pass one of these: `job` with `done_when` to hand a job off, `id` with `say` to tell \
             one something, or `ask` from inside one"
                .into(),
        ),
    }
}

fn start(store: &ArcStore, now_ms: u64, input: &Value, ctx: &ToolContext) -> Result<Value, String> {
    if job_in(&ctx.session_id).is_some_and(|id| of(store, id).is_some()) {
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
            Some(to.clone())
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
    let beside = (ctx.session_id.contains(ouro_core::waiting::BESIDE))
        .then(|| answered_in(store, &ctx.session_id))
        .flatten();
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
             done.\n\nThe job: {job}\nDone means: {done_when}\n"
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
             write to them yourself. Make it the whole result. When you can't go on without an \
             answer, call `hand_off` with `ask` and end your turn: the answer starts you again \
             here. If you have to stop early, end with why, what is done and which parts are left.",
        );
        let trust = ctx.trust.as_str();
        let mut task = store.wake_task(id.clone(), gist(job), prompt, trust, now_ms);
        task.created_by_session = Some(asker.clone());
        // The scan starts it. A build that doesn't know this kind of job leaves it alone.
        task.status = TASK_WATCHING.into();
        let record = HandOff {
            asker: asker.clone(),
            beside: beside.clone(),
            answer_to: answer_to.clone(),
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
    let back = match &answer_to {
        Some(_) => "to be told to the person where they asked",
        None => "in a turn of your own, since `answer_to` names no chat",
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

fn say(store: &ArcStore, now_ms: u64, input: &Value, ctx: &ToolContext) -> Result<Value, String> {
    let (Some(id), Some(words)) = (text(input, "id"), text(input, "say")) else {
        return Err("`id` and `say` go together: which job, and what to tell it".into());
    };
    let elsewhere = store.elsewhere();
    let chat = ouro_hands::chat_of(Some(store), ctx);
    let asks = asks::waits(store, id, now_ms);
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
        // What was held of a job whose result they have was not this.
        job.held &= !job.done || asks;
        let next = match (&job.question, task.status.as_str()) {
            _ if job.held && waits_for == Some(WaitsFor::Answer) => {
                "It is on hold, because they said to wait, and has asked them for a yes. What it \
                 asks for doesn't reflect this: if this changes it, have them deny that request. \
                 It reads this once `paused_work` lets it carry on and they have answered, or the \
                 time for that is up."
            }
            _ if job.held && waits_for == Some(WaitsFor::Question) => {
                "It is on hold, because they said to wait. Once `paused_work` lets it carry on, it \
                 asks them for a yes to something that doesn't reflect this. It reads this once \
                 they have answered or the time for that is up."
            }
            _ if job.held && waits_for == Some(WaitsFor::Call) => {
                "It is on hold, because they said to wait. Once `paused_work` lets it carry on, \
                 the call they approved runs as it was asked, before the job reads this. If this \
                 changes that call, stop the job there and hand it off again."
            }
            _ if job.held && waits_for == Some(WaitsFor::Running) => {
                "It is on hold, because they said to wait. The call they approved may be running \
                 already, and it finishes unless you stop it. If this changes that call, stop the \
                 job with `paused_work`: a call that hasn't begun then never runs, and one under \
                 way may be cut off or still go through. You hear no more of it, so look for \
                 yourself at what it did before you hand the job off again. Finding nothing yet \
                 doesn't mean it won't happen: tell them so if you can't be sure. If the job \
                 carries on, the call runs as it was asked, before the job reads this."
            }
            _ if job.held => {
                "It is on hold, because they said to wait, and reads this only once `paused_work` \
                 lets it carry on. It finishes the step it is in first: if that step is what is \
                 wrong, stop it there and hand the job off again."
            }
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
            _ if matches!(waits_for, Some(WaitsFor::Call | WaitsFor::Running)) => {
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
        job.said.push(Said {
            n: job.said_n,
            text: words.into(),
            tried: false,
        });
        // What comes of it now is told afresh.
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
    pub(crate) now_ms: u64,
    /// What it wrote, `None` when that is only in its history.
    pub text: Option<&'a str>,
    /// Why it stopped, `None` when it finished.
    pub stopped: Option<String>,
    /// It needs a yes, and goes on after the answer.
    pub waits: bool,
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
    let asks = asks::waits(arc, id, went.now_ms);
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
            job.held &= !job.said.is_empty() || asks;
            return Ok(());
        }
        let mut stopped = went.stopped;
        let known = read.said.last().map_or(0, |s| s.n);
        // Words that came later start it again anyway, and these go with them.
        if job.said.last().is_none_or(|s| s.n <= known) {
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
        // Words it hasn't read would start it again, and so would a yes. Both wait for a "carry on"
        // too.
        job.held &= !job.said.is_empty() || asks;
        job.ended = Some(ending(turn, went.text, stopped));
        Ok(())
    })
}

/// Whether the turn with this key did the work of job `id` since `began_ms`, and wasn't started by
/// somebody who wrote in its session.
fn is_own(key: &str, id: &str, began_ms: u64) -> bool {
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
    let last = keys.rfind(|key| is_own(key, id, began_ms));
    crate::resume::span(history, last.unwrap_or(first))
        .map(|(start, _, end)| &history[start..end])
        .unwrap_or_default()
}

/// Whether the last turn of handed-off job `id` came to its end.
pub(super) fn finished(arc: &ArcStore, id: &str) -> bool {
    let history = saved_history(arc, &format!("scheduled:{id}"));
    of(arc, id).is_some_and(|job| {
        ouro_core::turn::finished_reply(own_turn(&history, id, job.began_ms)).is_some()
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
    Ended { stopped, text }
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
            || !matches!(self.status(), "active" | "running")
                && self.job.ended.is_some()
                && self.job.said.is_empty()
                && self.job.question.is_none()
    }
}

/// The status of a task whose turn ended to wait for a yes.
const AWAITING: &str = "awaiting_approval";

/// Said of a job that waits for a yes when they told it to wait.
const ON_HOLD: &str = "They said to wait, so it is on hold: nobody is asked for a yes, and it does \
                       nothing more, until `paused_work` lets it carry on.";

/// Starts the jobs that can go on, and wakes the chats that jobs have news for.
pub(crate) fn scan(
    arc: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    quiet_after_ms: u64,
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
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
        if job.done && job.group.is_none() && !job.held {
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
        if row.job.done && !row.job.held {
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
            let ended = row.job.ended.as_ref();
            let ended = ended.map_or_else(|| "It was cancelled.".to_string(), how_it_ended);
            match row.job.held {
                true => format!("{ended}\n\n{ON_HOLD}"),
                false => ended,
            }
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
        rows[at].job.tell(Kind::Ended, text);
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
        return self::scan(arc, redactor, now_ms, quiet_after_ms, scan);
    }
    for row in &mut rows {
        if let Err(e) = wake(arc, row, now_ms, scan) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
        }
    }
    wake_for_sub_agents(arc, now_ms, scan)
}

/// The sub-agents on hold that the chat they work for is still to be told of. One of a job that is
/// held too is told of with the job.
fn untold(arc: &ArcStore) -> Vec<Untold> {
    let children = ChildRegistry::for_store(arc);
    let mut untold = children.untold();
    untold.retain(|held| {
        let job = job_in(&held.session).and_then(|id| of(arc, id));
        let Some(job) = job.filter(|job| job.held) else {
            return true;
        };
        if job.news.is_none() {
            children.told(held);
        }
        false
    });
    untold
}

/// What marks one hold of a sub-agent in the text that tells of it.
fn hold_mark(held: &Untold) -> String {
    format!("(`{}`, hold {})", held.id, held.nth)
}

/// Says that these sub-agents are on hold.
fn say_sub_agents_held<'a>(held: impl IntoIterator<Item = &'a Untold>) -> String {
    let each = held.into_iter().map(|held| {
        let of = job_in(&held.session).map_or(String::new(), |id| {
            format!(", for the job `{id}` you handed off")
        });
        format!("- {} {}{of}", held.task, hold_mark(held))
    });
    format!(
        "What they wrote may mean they want some work to wait, so these sub-agents are on hold. \
         They have not been told yet.\n{}\nAsk them whether it should carry on or be dropped. In \
         their chat, your turn does either with `paused_work`.",
        each.collect::<Vec<_>>().join("\n")
    )
}

/// Makes one reminder for each chat with sub-agents on hold that no turn of theirs could tell of.
fn wake_for_sub_agents(arc: &ArcStore, now_ms: u64, scan: &mut Scan) -> ouro_arc::Result<()> {
    let mut left = untold(arc);
    left.retain(|held| !turn_that_may_hear(arc, &held.chat, held.trust));
    while let Some(first) = left.first() {
        let (chat, trust, to) = (first.chat.clone(), first.trust, first.to.clone());
        let (these, others) = (left.into_iter()).partition::<Vec<_>, _>(|held| {
            held.chat == chat && held.trust == trust && held.to == to
        });
        left = others;
        let mut wake = arc.wake_task(
            // Named as a job's wake is, so only a turn with its trust sees it.
            format!("wake-{PREFIX}{}-{}", these[0].id, these[0].nth),
            "Work they may want to wait is on hold".into(),
            format!(
                "{}\n{}",
                say_sub_agents_held(&these),
                to.as_ref().map_or_else(|| no_chat(&chat), write_to)
            ),
            trust.as_str(),
            now_ms,
        );
        wake.created_by_session = Some(chat);
        if let Some(to) = &to {
            aim(&mut wake, to);
        }
        arc.create_local_task(&wake, None)?;
        let children = ChildRegistry::for_store(arc);
        these.iter().for_each(|held| children.told(held));
        scan.fired.push(wake.id);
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
        job.held = job.held && asks::waiting(arc, now_ms)?.contains(&row.id);
        return save_step(arc, row, None);
    };
    let before = rec.body.clone();
    let task = &mut rec.body;
    let mut starts = false;
    let ended = !matches!(task.status.as_str(), "active" | "running") && job.began_ms > 0;
    // A turn of its own for what it was told would leave the call it asks about behind, and the yes
    // would have nothing to run. The turn that goes on after the answer reads it.
    // Read after the job was: it may have been told to wait, or have asked, a moment ago.
    let asks = match job.held {
        _ if !ended => false,
        // One that goes on after an answer says itself how it ends.
        _ if goes_on(arc, &session) => true,
        // Whatever can't be read, no hold is lost for it.
        true => asks::waiting(arc, now_ms)?.contains(&row.id),
        // With no word yet of how it ended, it may have gone on after one question to the next.
        false if !job.said.is_empty() || job.ended.is_none() => {
            asks::waits_for(arc, &row.id, now_ms)?.is_some()
        }
        false => false,
    };
    if ended && job.held && (job.said.is_empty() || asks) {
        // They said to wait just as it ended, and nothing is left to hold.
        job.held = asks;
        if job.news.is_none() {
            job.still_on_hold(now_ms, quiet_after_ms);
        }
        if job.done {
            return save_step(arc, row, None);
        }
    }
    match task.status.as_str() {
        "active" | "running" => {
            let seen = arc.session_history_generation(&session)?;
            if seen != job.seen {
                (job.seen, job.moved_ms, job.stuck) = (seen, now_ms, None);
                // The step it was in when it was held may still end. That it is held stays news.
                job.quiet &= job.held;
                if !job.held && job.news.as_ref().is_some_and(|n| n.kind == Kind::Quiet) {
                    job.news = None;
                }
            }
            // One that waits for its turn stands still only if its last try failed. A restart
            // claims it afresh, so the time the machine was off doesn't count.
            let since = job.moved_ms.max(task.claimed_at_ms.unwrap_or_default());
            let works = task.status == "running" || job.stuck.is_some() || job.held;
            let still = works && now_ms.saturating_sub(since) >= quiet_after_ms;
            if still && job.question.is_none() && job.still_on_hold(since, 0) {
                return save_step(arc, row, None);
            }
            if still && !job.quiet && job.question.is_none() {
                job.quiet = true;
                let minutes = now_ms.saturating_sub(since) / 60_000;
                let history = saved_history(arc, &session);
                // Until its turn saves a step, the history is of the turn before it. A tick looks
                // for new history before it claims, at the same time.
                let saved_since = job.moved_ms > task.claimed_at_ms.unwrap_or_default();
                let now = || doing(if saved_since { &history } else { &[] }, redactor);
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
            if let Some(cp) = open.filter(|cp| job.asked.as_ref() != Some(&cp.id)) {
                let tool = redactor.redact(&cp.tool_call.name);
                let left = cp.expires_at_ms.saturating_sub(now_ms).div_ceil(60_000);
                let how_long = match job.held {
                    true => format!(". {ON_HOLD}"),
                    false => format!(
                        " within {left} min, and nobody can be asked for that where it was handed \
                         off. Without a yes it stops."
                    ),
                };
                let text = format!("It waits for approval to run `{tool}`{how_long}");
                job.asked = Some(cp.id);
                job.tell(Kind::Waits, text);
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
        }
        TASK_WATCHING => {}
        _ if job.question.is_some() => {
            task.status = TASK_WATCHING.into();
            task.enabled = true;
        }
        status if job.ended.is_none() => {
            // It waited for a yes and nothing kept how it went on, or a build that doesn't keep
            // that ran it.
            let history = saved_history(arc, &session);
            let turn = own_turn(&history, &row.id, job.began_ms);
            let why = match status {
                "failed" => Some("its turn failed"),
                AWAITING if ouro_core::turn::finished_reply(turn).is_some() => None,
                AWAITING if asks::ran_out(arc, &row.id, job.asked.as_deref())? => {
                    Some("nobody approved what it asked for in time, so that didn't run")
                }
                AWAITING => Some("it went on after they had answered, and that turn failed"),
                _ => None,
            };
            job.ended = Some(ending(turn, None, why.map(Into::into)));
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

/// Makes the reminder that tells the asker the job's news, unless a turn of theirs is running,
/// which reads it itself.
fn wake(arc: &ArcStore, row: &mut Row, now_ms: u64, scan: &mut Scan) -> ouro_arc::Result<()> {
    let (Some(news), Some(task)) = (row.job.news.clone(), &row.task) else {
        return Ok(());
    };
    let trust = resolve_task_trust(&task.body);
    if turn_that_may_hear(arc, &row.job.asker, trust) {
        return Ok(());
    }
    let what = match news.kind {
        Kind::Asks => "A job you handed off asks something",
        Kind::Quiet => "A job you handed off has gone quiet",
        Kind::Waits => "A job you handed off waits for a yes",
        Kind::Ended => "A job you handed off is over",
    };
    let mut wake = arc.wake_task(
        format!("wake-{}-{}", row.id, row.job.news_n),
        format!("{what}: {}", task.body.title),
        format!(
            "{what}.\n{}",
            row.job.body(&row.id, trust, news.kind, &news.text)
        ),
        trust.as_str(),
        now_ms,
    );
    wake.created_by_session = Some(row.job.asker.clone());
    if let Some(to) = &row.job.answer_to {
        aim(&mut wake, to);
    }
    row.job.told();
    save(arc, &[row], Some(&wake))?;
    scan.fired.push(wake.id);
    Ok(())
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

/// A turn that runs, for the jobs of its chat.
struct RunningTurn {
    trust: Trust,
    /// The key of the message it answers.
    answers: Option<String>,
    /// It goes on after an answer to what it asked, or after the time for one.
    goes_on: bool,
}

type Running = HashMap<(PathBuf, String), RunningTurn>;

/// The turns running in this process, by their bundle's database and session.
fn running_turns() -> MutexGuard<'static, Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn runs in `session` that may hear what a job with `trust` says.
fn turn_that_may_hear(arc: &ArcStore, session: &str, trust: Trust) -> bool {
    (running_turns().get(&turn_key(arc, session))).is_some_and(|turn| turn.trust >= trust)
}

/// Whether a turn that goes on after an answer runs in `session`.
fn goes_on(arc: &ArcStore, session: &str) -> bool {
    (running_turns().get(&turn_key(arc, session))).is_some_and(|turn| turn.goes_on)
}

/// The key of what the turn that runs in `session` answers.
fn answered_in(arc: &ArcStore, session: &str) -> Option<String> {
    let turns = running_turns();
    turns.get(&turn_key(arc, session))?.answers.clone()
}

/// A running turn's hold on the news of the jobs its chat handed off, and on what its own job is
/// told, until it is dropped.
pub(crate) struct InTurn<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    trust: Trust,
    answers: Option<String>,
    goes_on: bool,
}

impl<'a> InTurn<'a> {
    pub(crate) fn begin(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        trust: Trust,
        answers: Option<&str>,
        goes_on: bool,
    ) -> Self {
        let key = turn_key(arc, session);
        let answers = answers.map(Into::into);
        let turn = RunningTurn {
            trust,
            answers: answers.clone(),
            goes_on,
        };
        running_turns().insert(key.clone(), turn);
        Self {
            arc,
            redactor,
            key,
            trust,
            answers,
            goes_on,
        }
    }

    /// The news held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        let news = news(self.arc, &self.key.1, self.trust, history);
        news.iter().map(|text| self.redactor.redact(text)).collect()
    }

    /// Ends the hold. When the turn finished its work, what the model answered after is told; the
    /// rest is told by the next scan. `outcome` is how the turn ended, if it did.
    pub(crate) fn end(self, history: &[Message], outcome: Option<&TurnOutcome>, now_ms: u64) {
        let session = &self.key.1;
        let Some(outcome) = outcome.filter(|o| crate::answered_or_waits(o)) else {
            return;
        };
        if let Some(id) = session.strip_prefix("scheduled:") {
            // Any other turn in its session, one somebody wrote there, isn't the job's end.
            let own =
                |key: &String| of(self.arc, id).is_some_and(|job| is_own(key, id, job.began_ms));
            let ended = match outcome {
                TurnOutcome::Completed { text, .. }
                    if self.goes_on && self.answers.as_ref().is_some_and(own) =>
                {
                    Some(ending(history, Some(&self.redactor.redact(text)), None))
                }
                _ => None,
            };
            // One it asked in another turn since may still be open.
            let ended = ended.filter(|_| !asks::is_open(self.arc, id, now_ms));
            settle_own(self.arc, id, history, ended);
        }
        settle(self.arc, session, self.trust, history);
    }
}

impl Drop for InTurn<'_> {
    fn drop(&mut self) {
        running_turns().remove(&self.key);
    }
}

/// The jobs the chat `session` handed off that have work to do on this machine, held or not,
/// oldest first. One that is over still counts while something of it is `alive`: a turn that went
/// on after an approval, or a sub-agent. So does one that can't be read, so that no "wait" misses
/// it.
pub(crate) fn at_work(
    arc: &ArcStore,
    session: &str,
    now_ms: u64,
    alive: impl Fn(&str) -> bool,
) -> Vec<(String, HandOff)> {
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let asking = asks::waiting(arc, now_ms);
    let jobs = jobs.filter_map(|rec| {
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
        if job.asker != session {
            return None;
        }
        let Ok(task) = arc.get_scheduled_task(&rec.id) else {
            return Some((rec.id, job));
        };
        let task = task?.body;
        let asks = (asking.as_ref()).map_or(true, |asking| asking.contains(&rec.id));
        let works = job.has_work(&task.status, asks) || alive(&rec.id);
        let here = !arc.elsewhere()(task.machine_id.as_deref());
        (works && here).then_some((rec.id, job))
    });
    let mut jobs: Vec<_> = jobs.collect();
    jobs.sort_by(|a, b| a.0.cmp(&b.0));
    jobs
}

/// Whether job `id` works, or starts by itself.
pub(crate) fn has_work(arc: &ArcStore, id: &str, now_ms: u64) -> bool {
    let task = arc.get_scheduled_task(id).ok().flatten();
    of(arc, id)
        .zip(task)
        .is_some_and(|(job, task)| job.has_work(&task.body.status, asks::waits(arc, id, now_ms)))
}

/// The jobs on hold, which don't start.
pub(crate) fn on_hold(arc: &ArcStore) -> ouro_arc::Result<Vec<String>> {
    let jobs = arc.list(KIND_HAND_OFFS)?.into_iter();
    let held = jobs.filter(|rec| rec.body["held"] == true);
    Ok(held.map(|rec| rec.id).collect())
}

/// Tells the chat that job `id` is on hold, when the turn that should have said so ended first.
pub(crate) fn say_held(arc: &ArcStore, id: &str) -> Result<(), String> {
    update(arc, id, |job, _| {
        if job.held && !job.quiet {
            job.quiet = true;
            let text = "What they wrote may mean they want it to wait, so it is on hold. They have \
                        not been told yet.";
            match job.news.take() {
                // How its turn ended isn't lost for it.
                Some(news) if matches!(news.kind, Kind::Ended | Kind::Waits) => {
                    job.tell(news.kind, format!("{}\n\n{text} {ON_HOLD}", news.text));
                }
                _ => job.tell(Kind::Quiet, text.into()),
            }
        }
        Ok(())
    })
}

/// Keeps whether job `id` is `held`, so a restart doesn't let it go on.
pub(crate) fn hold(arc: &ArcStore, id: &str, held: bool, now_ms: u64) -> Result<(), String> {
    let asks = asks::waits(arc, id, now_ms);
    let held = update(arc, id, |job, _| {
        // Only a sub-agent is left of one that is done, unless a yes would have it go on.
        let held = held && (!job.done || asks);
        if job.held != held {
            // Being held is not standing still by itself, and is told of once.
            (job.held, job.quiet, job.moved_ms) = (held, false, now_ms);
            if job.news.as_ref().is_some_and(|n| n.kind == Kind::Quiet) {
                job.news = None;
            }
        }
        Ok(held)
    })?;
    asks::hold(arc, id, held, now_ms);
    Ok(())
}

impl HandOff {
    /// Has the asker told, once, that it is still on hold, when it has been for `after_ms`. Whether
    /// it does.
    fn still_on_hold(&mut self, now_ms: u64, after_ms: u64) -> bool {
        let still = self.held && !self.quiet;
        if !still || now_ms.saturating_sub(self.moved_ms) < after_ms {
            return false;
        }
        self.quiet = true;
        let text = "It is still on hold, since they said to wait, and nobody has said what becomes \
                    of it.";
        self.tell(Kind::Quiet, text.into());
        true
    }

    pub(crate) fn job(&self) -> &str {
        &self.job
    }

    /// Whether it has something to do, or will once somebody answers what it `asks`.
    fn has_work(&self, status: &str, asks: bool) -> bool {
        let due =
            matches!(status, "active" | "running") || self.began_ms == 0 || !self.said.is_empty();
        asks || status != "cancelled" && !self.done && due
    }

    /// The number of the last words it was told and may not have read, 0 for none.
    pub(crate) fn last_words(&self) -> u32 {
        self.said.last().map_or(0, |said| said.n)
    }
}

/// What a running turn in `session` hasn't read yet: the news of the jobs its chat handed off,
/// the questions that wait for an answer from there, and what its own job has been told.
fn news(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) -> Vec<String> {
    let mut news = Vec::new();
    if let Some(id) = session.strip_prefix("scheduled:")
        && let Some(job) = of(arc, id)
    {
        let head = format!("{NEWS_PREFIX} this job (`{id}`) was cancelled.");
        // One that only ended its own runs still has this one to finish.
        if asks::cancelled(arc, session) && answered(history, &head).is_none() {
            news.push(format!("{head} Stop now: nobody waits for its result."));
        }
        for said in &job.said {
            if heard(history, id, said.n).is_none() {
                let mark = mark(id, said.n);
                news.push(format!(
                    "{NEWS_PREFIX} the conversation this job came from tells you {mark}:\n{}",
                    said.text
                ));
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
    let mut held = untold(arc);
    held.retain(|held| {
        held.chat == session
            && held.trust <= trust
            && answered_since(history, |text| text.contains(&hold_mark(held))).is_none()
    });
    if !held.is_empty() {
        news.push(format!("{NEWS_PREFIX} {}", say_sub_agents_held(&held)));
    }
    news
}

/// Drops what job `id` was told and has answered after, and keeps that a turn which went on after
/// a yes finished: its task still has the outcome of the turn that stopped to ask. `ended` is how,
/// `None` when the turn didn't finish.
fn settle_own(arc: &ArcStore, id: &str, history: &[Message], ended: Option<Ended>) {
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
        }
        Ok(())
    });
}

/// Marks what the model of a turn that finished in `session` answered after as told.
fn settle(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) {
    // Unsaved, it is told again: twice rather than never.
    for held in untold(arc) {
        let shows = |text: &str| text.contains(&hold_mark(&held));
        if held.chat == session && answered_since(history, shows) == Some(true) {
            ChildRegistry::for_store(arc).told(&held);
        }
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

/// The unfinished jobs handed off in `session` that a turn with `trust` may hear of.
fn asked_here(arc: &ArcStore, session: &str, trust: Trust) -> Vec<(String, HandOff)> {
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let jobs = jobs.filter_map(|rec| {
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
        if job.done && !job.held || job.asker != session {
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
