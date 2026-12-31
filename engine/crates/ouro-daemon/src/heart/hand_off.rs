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
//!
//! A job can go to a coding tool instead ([`crate::heart::coding_tools`]). Its task then has no
//! turns: it stays `watching` while the tool works, and what the tool's `status` prints takes the
//! place of a history.

use crate::heart::coding_tools::{
    Do, Failed, Held, Run, State, Status, Tools, busy_until, hold, is_held,
};
use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_WATCHING,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, ContentBlock, Message, OsRng, Role, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::now::{NEWS_PREFIX, gist};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

/// A job handed off, kept under the id of the scheduled task that runs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HandOff {
    /// The session to wake: the chat the job was handed off in.
    asker: String,
    /// The `send_message` arguments that reach the person where they asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_to: Option<Value>,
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
    /// How its last turn ended, until the asker has been told.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<Ended>,
    /// What the asker hasn't been told yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    news: Option<News>,
    /// The number of the newest piece of news.
    news_n: u32,
    /// The turn whose `say` was last refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<Refused>,
    /// Nothing is left to do or tell, unless it is told to go on.
    pub(crate) done: bool,
    /// The coding tool that does it, when no strand does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<Run>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Refused {
    session: String,
    /// The number of the question it was told.
    news_n: u32,
    /// It speaks to the asker's chat, so the question is told once it has finished.
    speaks_to_asker: bool,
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

    /// `text` as a turn of `chat` reads it: its links are for the chat that asked for the job.
    fn for_chat(&mut self, chat: &str, text: String) -> String {
        if self.asker == chat {
            return text;
        }
        self.keep_hidden(&text);
        without_keys(&text)
    }

    /// The news has reached the asker, or is on its way in a reminder of its own.
    fn told(&mut self) {
        if self.news.take().is_some_and(|n| n.kind == Kind::Ended) {
            self.done = true;
            self.ended = None;
            if let Some(tool) = &mut self.tool {
                tool.unheard = None;
            }
        }
    }

    /// How the news begins, which is how a history is seen to hold it.
    fn head(&self, id: &str) -> String {
        format!(
            "{NEWS_PREFIX} a job you handed off has news (`{id}`, news {}).",
            self.news_n
        )
    }

    /// The question of the newest news, for a turn that isn't the one asking it: that turn has been
    /// told, and two would ask the same thing.
    fn aside(&self, id: &str, question: &str) -> String {
        format!(
            "{}\n{question}\n\nThe job: {}\nThat turn asks them, so don't ask them too, unless \
             they say it never reached them. Once they answer it here, or if you know the answer \
             for certain, pass it on with `hand_off` {}.",
            self.aside_head(id),
            self.job,
            json!({"id": id, "say": "<the answer, in their words>"})
        )
    }

    fn aside_head(&self, id: &str) -> String {
        format!(
            "{NEWS_PREFIX} a job you handed off waits for an answer, and another turn of yours has \
             been told (`{id}`, news {}).",
            self.news_n
        )
    }

    /// The turn that was told the newest news by a refusal, when it speaks to the asker's chat.
    fn told_by_refusal(&self) -> Option<&str> {
        let refused = self.refused.as_ref()?;
        let speaks = refused.speaks_to_asker && refused.news_n == self.news_n;
        speaks.then_some(&refused.session)
    }

    /// How `say` begins when the tool has just asked something, which tells that question too.
    fn refusal(&self, id: &str) -> String {
        format!(
            "Not told, because it has asked something since you last heard (`{id}`, news {}).",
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
            Some(to) => format!(
                "Write to them with `send_message` and exactly these arguments, plus `text`: {to}\n"
            ),
            None => format!(
                "It was handed off in session `{}`, which has no chat to answer in. If someone \
                 waits for this, `send_message` it to them where they talk with you.\n",
                self.asker
            ),
        });
        body.push_str(&match kind {
            Kind::Asks => format!(
                "It waits for the answer. If you know it for certain, give it yourself; otherwise \
                 ask them. Pass it on with `hand_off` {}.",
                json!({"id": id, "say": "<the answer, in their words>"})
            ),
            Kind::Quiet => {
                let look = if trust == Trust::Family && self.tool.is_none() {
                    format!("See where it stands with `peek_session` on `scheduled:{id}`. ")
                } else {
                    String::new()
                };
                format!(
                    "{look}It goes on by itself if it can. `hand_off` with `id` and `say` tells it \
                     something, and `cancel_scheduled_task` stops it."
                )
            }
            Kind::Ended if self.tool.as_ref().is_some_and(|t| t.handle.is_none()) => {
                "It can't go on from here: to try again, hand it off again with `job`.".into()
            }
            Kind::Ended => {
                let close = match self.tool {
                    Some(_) => " Once nothing is left, `cancel_scheduled_task` closes it.",
                    None => "",
                };
                format!(
                    "Check this against what done means, then give them the result. `hand_off` {} \
                     has it go on from here, with all it has learned.{close}",
                    json!({"id": id, "say": "<what is still to do>"})
                )
            }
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
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let done = self.tools.execute_cancellable(call, ctx, cancel);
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

/// Changes job `id` and its task in one transaction, if `change` changed them. `change` says no
/// with why.
fn update<T>(
    arc: &ArcStore,
    id: &str,
    change: impl FnOnce(&mut HandOff, &mut ScheduledTask) -> Result<T, String>,
) -> Result<T, String> {
    let missing = || format!("no job `{id}` was handed off here; list_scheduled_tasks shows yours");
    let changed = arc.transaction(|tx| {
        let (Some(rec), Some(task_rec)) = (
            tx.get_record(KIND_HAND_OFFS, id)?,
            tx.get_record(KIND_SCHEDULED_TASKS, id)?,
        ) else {
            return Ok(Err(missing()));
        };
        let mut job: HandOff = serde_json::from_value(rec.body)?;
        let mut task: ScheduledTask = serde_json::from_value(task_rec.body)?;
        let (job_was, task_was) = (job.clone(), task.clone());
        let done = change(&mut job, &mut task);
        if done.is_ok() && job != job_was {
            let body = serde_json::to_value(&job)?;
            tx.cas_update(KIND_HAND_OFFS, id, rec.generation, &body)?;
        }
        if done.is_ok() && task != task_was {
            let body = serde_json::to_value(&task)?;
            tx.cas_update(KIND_SCHEDULED_TASKS, id, task_rec.generation, &body)?;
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
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Result<Value, String> {
    ctx.needs_friend("hand_off")?;
    let given = |key: &str| text(input, key).is_some();
    match (given("job"), given("say") || given("id"), given("ask")) {
        (true, false, false) => start(store, redactor, now_ms, input, ctx, tools, cancel),
        (false, true, false) => say(store, redactor, now_ms, input, ctx, tools, cancel),
        (false, false, true) => ask(store, redactor, input, ctx),
        _ => Err(
            "pass one of these: `job` with `done_when` to hand a job off, `id` with `say` to tell \
             one something, or `ask` from inside one"
                .into(),
        ),
    }
}

/// The coding tool `input` hands the job to, `None` for a strand.
fn tool_for(
    input: &Value,
    ctx: &ToolContext,
    tools: Option<&Tools>,
) -> Result<Option<Run>, String> {
    let Some(name) = text(input, "to") else {
        return match text(input, "cwd") {
            None => Ok(None),
            Some(_) => Err("`cwd` goes with `to`; without `to`, name the folder in `job`".into()),
        };
    };
    if ctx.trust != Trust::Family {
        return Err(
            "only a turn with Family trust can hand a job to a coding tool, because nothing \
             confines it. Leave `to` out to do it yourself."
                .into(),
        );
    }
    tools
        .ok_or("no coding tool can be reached from here")?
        .find(name)?;
    let cwd = text(input, "cwd").ok_or("`cwd` is required with `to`: the folder it works in")?;
    let cwd = std::path::Path::new(cwd);
    if !(cwd.is_absolute() && cwd.is_dir()) {
        return Err(format!(
            "`cwd` must be the full path of a folder here, and `{}` isn't. If you can't make it in \
             this turn, hand that off as a job without `to`, and start the tool once you are woken",
            cwd.display()
        ));
    }
    Ok(Some(Run {
        name: name.into(),
        cwd: cwd.into(),
        ..Run::default()
    }))
}

fn start(
    store: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Result<Value, String> {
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
    let tool = tool_for(input, ctx, tools)?;
    let asker = ouro_hands::chat_of(Some(store), ctx);
    let made = format!("{PREFIX}{now_ms}-{}", random_hex(&OsRng, 4));
    let mut ids = Vec::new();
    let mut rows = Vec::new();
    let mut briefs = Vec::new();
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
            let how = match &tool {
                None => {
                    "If that names a plan, read it first and do this as part of it, not beside it."
                }
                // The plan is on the agent's desk, which the tool has no way to look up.
                Some(_) => {
                    "If that names a plan, it is kept where this job came from. Do this as part of \
                     it, and ask when you need more of it than you were given."
                }
            };
            prompt.push_str(&format!("Part of: {part_of}\n{how}\n"));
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
        let ask = match &tool {
            None => {
                "call `hand_off` with `ask` and end your turn: the answer starts you again here"
            }
            Some(_) => "ask it as the last thing you write and stop: the answer comes to you here",
        };
        let let_down = match &tool {
            None => {
                "If one of your own tools failed, or left out something this needed, report it with \
                 report_friction even if you found a way round it, and say so in the result."
            }
            Some(_) => {
                "If something you work with failed, or left out something this needed, say so in \
                 the result even if you found a way round it."
            }
        };
        prompt.push_str(&format!(
            "\nYour final text goes back to that conversation, which tells the person, so don't \
             write to them yourself. Make it the whole result. {let_down} When you can't go on \
             without an answer, {ask}. If you have to stop early, end with why, what is done and \
             which parts are left."
        ));
        let trust = ctx.trust.as_str();
        let mut task = store.wake_task(id.clone(), gist(job), prompt, trust, now_ms);
        task.created_by_session = Some(asker.clone());
        // The scan starts it. A build that doesn't know this kind of job leaves it alone.
        task.status = TASK_WATCHING.into();
        let record = HandOff {
            asker: asker.clone(),
            answer_to: answer_to.clone(),
            job: job.into(),
            done_when: done_when.into(),
            words: words.map(Into::into),
            part_of: part_of.map(Into::into),
            group: (tries > 1).then(|| made.clone()),
            nth,
            // A strand's begin when the scan starts it.
            began_ms: tool.as_ref().map_or(0, |_| now_ms.max(1)),
            moved_ms: tool.as_ref().map_or(0, |_| now_ms),
            tool: tool.clone().map(|run| Run {
                busy_until_ms: busy_until(now_ms),
                ..run
            }),
            ..HandOff::default()
        };
        briefs.push(task.prompt.clone());
        rows.push((id.clone(), json!(task), json!(record)));
        ids.push(id);
    }
    let held = tool
        .as_ref()
        .map(|_| ids.iter().map(|id| hold(id)).collect::<Vec<_>>());
    let saved = store.transaction(|tx| {
        for (id, task, record) in &rows {
            tx.put_record(KIND_SCHEDULED_TASKS, id, task)?;
            tx.put_record(KIND_HAND_OFFS, id, record)?;
        }
        Ok(())
    });
    saved.map_err(|e| e.to_string())?;
    let not_started = match (tool.as_ref(), tools, held) {
        (Some(run), Some(tools), Some(held)) => start_tool(
            store, redactor, now_ms, tools, run, &held, &ids, &briefs, cancel,
        )?,
        _ => Vec::new(),
    };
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
    let mut done = json!({
        "handed_off": ids,
        "next": format!(
            "It works on its own now. You are woken once each when it ends, asks something or goes \
             quiet, {back}, so don't wait for it or look in on it. Tell the person you're on it.{unplaced}"
        ),
    });
    if !not_started.is_empty() {
        done["not_started"] = json!(not_started);
    }
    Ok(done)
}

/// Starts the coding tool on each of the jobs `ids` at once, and returns why some didn't start.
/// When none did, nothing is left of them.
#[allow(clippy::too_many_arguments)]
fn start_tool(
    store: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    tools: &Tools,
    run: &Run,
    _held: &[Held],
    ids: &[String],
    briefs: &[String],
    cancel: &CancelToken,
) -> Result<Vec<String>, String> {
    let started: Vec<Result<String, Failed>> = std::thread::scope(|threads| {
        let each: Vec<_> = ids
            .iter()
            .zip(briefs)
            .map(|(id, brief)| threads.spawn(|| tools.run(id, run, Do::Start(brief), cancel)))
            .collect();
        let end = |t: std::thread::ScopedJoinHandle<'_, _>| {
            t.join().unwrap_or_else(|_| {
                Err(Failed {
                    why: "`start` crashed".into(),
                    cut_off: true,
                })
            })
        };
        each.into_iter().map(end).collect()
    });
    let none = started.iter().all(Result::is_err);
    let mut goes_on = false;
    let mut why = Vec::new();
    let mut to_stop = Vec::new();
    // All are saved before any is stopped, which may take minutes.
    for (id, started) in ids.iter().zip(started) {
        let stop = update(store, id, |job, task| {
            let cancelled = task.status == "cancelled";
            if let Some(tool) = &mut job.tool {
                tool.busy_until_ms = 0;
            }
            match started {
                Ok(printed) => {
                    let first = printed.lines().map(str::trim).find(|l| !l.is_empty());
                    if let Some(tool) = &mut job.tool {
                        tool.handle = Some(first.unwrap_or(id).into());
                        tool.to_stop = cancelled;
                    }
                    goes_on |= !cancelled;
                    if cancelled {
                        why.push(format!("`{id}`: it was cancelled while it started"));
                    }
                }
                Err(failed) => {
                    let mut e = redactor.redact(&failed.why);
                    if failed.cut_off {
                        e.push_str(&maybe_runs(run));
                    }
                    if let Some(tool) = &mut job.tool {
                        (tool.to_stop, tool.cut_off) = (failed.cut_off, failed.cut_off);
                    }
                    why.push(format!("`{id}`: {e}"));
                    if none || cancelled {
                        task.status = "cancelled".into();
                        (job.done, job.group) = (true, None);
                    } else {
                        end(job, task, Some(e), String::new());
                    }
                    task.enabled = false;
                }
            }
            Ok(job.tool.clone().filter(|tool| tool.to_stop))
        })?;
        to_stop.extend(stop.map(|run| (id, run, why.len() - 1)));
    }
    for (id, run, at) in to_stop {
        let how = run_stop(store, now_ms, tools, id, &run, &CancelToken::new());
        // What it says of one whose `start` was cut off is in `maybe_runs` already.
        if run.handle.is_some() {
            why[at].push_str(&format!(", and {how}"));
        }
    }
    if none {
        return Err(format!("Nothing was handed off. {}", why.join("\n")));
    }
    if !goes_on {
        return Err(format!("Nothing goes on. {}", why.join("\n")));
    }
    Ok(why)
}

/// Runs `stop` for a job that is over and says how that went, after "it". One that was cut off is
/// run again by the scan.
fn run_stop(
    arc: &ArcStore,
    now_ms: u64,
    tools: &Tools,
    id: &str,
    run: &Run,
    cancel: &CancelToken,
) -> String {
    let (settled, how) = match tools.run(id, run, Do::Stop, cancel) {
        Ok(_) if run.handle.is_none() => (
            true,
            format!(
                "may still be running: its `start` was cut off, so `stop` could only go by the \
                 job's id. Check with `{}` itself, in a job if you have no shell here",
                run.name
            ),
        ),
        Ok(_) => (true, "is stopped".to_string()),
        Err(e) if e.cut_off => (
            false,
            format!(
                "may still be running: {}. `stop` is run again until it works",
                e.why
            ),
        ),
        Err(e) => (
            true,
            format!(
                "may still be running, because it couldn't be stopped: {}; cancel it again to try once more",
                e.why
            ),
        ),
    };
    // Unsaved, `stop` runs once more, which does no harm.
    if settled {
        let _ = stopped(arc, id, now_ms);
    }
    how
}

/// `stop` of job `id` has run. Says whether it is to run again, because a `start` or `say` from
/// before that may still set the tool going.
pub(crate) fn stopped(arc: &ArcStore, id: &str, now_ms: u64) -> Result<bool, String> {
    update(arc, id, |job, _| {
        let Some(tool) = &mut job.tool else {
            return Ok(false);
        };
        // Another daemon was starting it, so its name went with that.
        tool.cut_off |= tool.to_stop && tool.handle.is_none();
        tool.to_stop &= tool.busy_until_ms > now_ms;
        Ok(tool.to_stop)
    })
}

/// What to add when nobody can tell whether `start` did its work.
fn maybe_runs(run: &Run) -> String {
    format!(
        ". `stop` is run for it with the job's id as its name, but it may be running all the same: \
         check with `{}` itself before you start another, in a job if you have no shell here",
        run.name
    )
}

/// A coding tool's job is over: `stopped` is why, unless it finished.
fn end(job: &mut HandOff, task: &mut ScheduledTask, stopped: Option<String>, text: String) {
    (job.question, job.news) = (None, None);
    job.ended = Some(Ended { stopped, text });
    task.status = "completed".into();
    task.enabled = false;
}

/// `text` with a result that nobody may have heard yet, kept until they are told.
fn with_unheard(job: &HandOff, text: String) -> String {
    match job.tool.as_ref().and_then(|tool| tool.unheard.as_ref()) {
        Some(before) => format!("{text}\n\nBefore it was told more: {before}"),
        None => text,
    }
}

/// Keeps what `status` of job `id`'s coding tool showed, or why it can't be read. `asked` is the
/// job as it was when `status` began, and `since_ms` when this process first looked. Says whether
/// to look again.
pub(crate) fn looked(
    arc: &ArcStore,
    id: &str,
    asked: &Run,
    found: Result<Status, String>,
    now_ms: u64,
    since_ms: u64,
    quiet_after_ms: u64,
) -> Result<bool, String> {
    update(arc, id, |job, task| {
        if task.status != TASK_WATCHING {
            return Ok(false);
        }
        let Some(tool) = job.tool.as_mut() else {
            return Ok(false);
        };
        // It was told something while `status` ran, so this may be from before that.
        if tool.shown != asked.shown || tool.told != asked.told {
            return Ok(true);
        }
        match found {
            Err(why) => job.stuck = Some(why),
            Ok(status) if status.printed == tool.shown => job.stuck = None,
            Ok(status) => {
                let reply = status.reply();
                let known = tool.reply.as_ref() == Some(&reply);
                match status.state {
                    // Without a turn to tell them apart, the same words after this are new ones.
                    State::Working if status.turn.is_none() => tool.reply = None,
                    State::Working => {}
                    State::Asking | State::Stopped => tool.reply = Some(reply),
                }
                (tool.shown, tool.text) = (status.printed, status.text.clone());
                job.stuck = None;
                // A reply it still shows is no sign that it took in what it was told since.
                if status.state == State::Working || !known {
                    (job.moved_ms, job.quiet) = (now_ms, false);
                }
                match status.state {
                    State::Asking | State::Stopped if known => {}
                    State::Asking => {
                        let asks = with_unheard(job, format!("It asks: {}", status.text));
                        job.tell(Kind::Asks, asks);
                        job.question = Some(status.text);
                    }
                    // What it asked was answered where it works, and its silence is over.
                    State::Working => (job.question, job.news) = (None, None),
                    State::Stopped => {
                        let text = with_unheard(job, status.text);
                        end(job, task, status.why, text);
                        return Ok(false);
                    }
                }
            }
        }
        let still_ms = now_ms.saturating_sub(job.moved_ms.max(since_ms));
        if still_ms >= quiet_after_ms && !job.quiet && job.question.is_none() {
            job.quiet = true;
            let why = match &job.stuck {
                Some(why) => format!("Where it stands can't be read: {why}"),
                None => "It may be in one long step, or stuck.".into(),
            };
            let wrote = match job.tool.as_ref().map_or("", |t| t.text.trim()) {
                "" => String::new(),
                last => format!(" The last thing it showed:\n{last}"),
            };
            let minutes = still_ms / 60_000;
            let quiet = format!(
                "It has gone quiet: it shows nothing new for {minutes} minutes. {why}{wrote}"
            );
            job.tell(Kind::Quiet, with_unheard(job, quiet));
        }
        Ok(true)
    })
}

/// Cancels job `id` if a coding tool does it, and in the same save that the tool is still to stop,
/// so a restart before [`stop`] can't leave it running. `held` is from before that.
pub(crate) fn cancelled(arc: &ArcStore, held: &Held, id: &str) -> Result<(), String> {
    if of(arc, id).is_none_or(|job| job.tool.is_none()) {
        return Ok(());
    }
    update(arc, id, |job, task| {
        if let Some(tool) = &mut job.tool {
            let starts = tool.handle.is_none() && task.status == TASK_WATCHING;
            // Nothing here is starting it, so a daemon that has stopped was.
            tool.cut_off |= starts && !held.was_held;
            tool.to_stop |= tool.handle.is_some() || tool.cut_off || starts;
        }
        (task.status, task.enabled) = ("cancelled".into(), false);
        Ok(())
    })
}

/// Stops the coding tool of job `id`, which has just been [`cancelled`], and says how that went.
/// `None` when no coding tool does it. `held` is from before that.
pub(crate) fn stop(
    arc: &ArcStore,
    held: &Held,
    now_ms: u64,
    id: &str,
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Option<String> {
    let run = of(arc, id)?.tool?;
    Some(match tools {
        _ if !run.to_stop => "never got going".into(),
        _ if run.handle.is_none() && held.was_held => {
            "was still starting, and is stopped as soon as it has".into()
        }
        Some(tools) => run_stop(arc, now_ms, tools, id, &run, cancel),
        None => "may still be running: it can't be reached from here".into(),
    })
}

/// The coding tool of job `id`, unless the job is over.
fn watched(arc: &ArcStore, id: &str) -> Result<Option<Run>, String> {
    let task = arc.get_scheduled_task(id).map_err(|e| e.to_string())?;
    let watching = task.is_some_and(|t| t.body.status == TASK_WATCHING);
    Ok(of(arc, id).filter(|_| watching).and_then(|job| job.tool))
}

/// Tells a job more. A link in what its coding tool's commands print is for the asker alone.
fn say(
    store: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Result<Value, String> {
    let said = say_whole(store, redactor, now_ms, input, ctx, tools, cancel);
    let job = text(input, "id").and_then(|id| of(store, id));
    if job.is_none_or(|job| job.asker == ouro_hands::chat_of(Some(store), ctx)) {
        return said;
    }
    let id = text(input, "id").unwrap_or_default();
    match said {
        Ok(told) => {
            let mut shown = hide_from_others(store, id, &told);
            if shown != told {
                shown["hidden"] = json!(WHOLE_JOB);
            }
            Ok(shown)
        }
        Err(why) => {
            let shown = hide_from_others(store, id, &json!(why));
            Err(match shown.as_str() {
                Some(shown) if shown != why => format!("{shown}\n({WHOLE_JOB})"),
                _ => why,
            })
        }
    }
}

/// `said` of job `id` for a chat that didn't hand it off: its links' keys hidden, and what had one
/// kept for `wrote`.
pub(crate) fn hide_from_others(store: &ArcStore, id: &str, said: &Value) -> Value {
    fn keep(job: &mut HandOff, said: &Value) {
        match said {
            Value::String(text) => job.keep_hidden(text),
            Value::Array(items) => items.iter().for_each(|item| keep(job, item)),
            Value::Object(map) => map.values().for_each(|item| keep(job, item)),
            _ => {}
        }
    }
    let shown = ouro_core::redact::hide_link_keys_in(said);
    if shown != *said {
        // A failure only leaves `wrote` without it, and the reply still has to be given.
        let _ = update(store, id, |job, _| {
            keep(job, said);
            Ok(())
        });
    }
    shown
}

fn say_whole(
    store: &ArcStore,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Result<Value, String> {
    let (Some(id), Some(words)) = (text(input, "id"), text(input, "say")) else {
        return Err("`id` and `say` go together: which job, and what to tell it".into());
    };
    let elsewhere = store.elsewhere();
    let chat = ouro_hands::chat_of(Some(store), ctx);
    let may = |job: &HandOff, task: &ScheduledTask| {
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
        Ok(())
    };
    let tool = update(store, id, |job, task| {
        may(job, task)?;
        let starts = job.tool.as_ref().is_some_and(|run| run.handle.is_none());
        match task.status.as_str() {
            "completed" if starts => Err(format!(
                "job `{id}` never got going; hand it off again with `job`"
            )),
            _ if starts => Err(format!("job `{id}` hasn't started yet; say it once it has")),
            _ if job
                .tool
                .as_ref()
                .is_some_and(|run| run.busy_until_ms > now_ms)
                && !is_held(id) =>
            {
                Err(format!(
                    "Not told: the daemon stopped while job `{id}` was being told something else, \
                     which may still be under way. Say it again in a few minutes."
                ))
            }
            _ => Ok(job.tool.clone().map(|run| (run, job.news_n))),
        }
    })?;
    let (tool, news_n) = tool.unzip();
    let held = tool.as_ref().map(|_| hold(id));
    if held.as_ref().is_some_and(|held| held.was_held) {
        return Err(format!(
            "Not told: job `{id}` is being told something else, or stopped, right now. Say it once \
             that is over."
        ));
    }
    let began = Instant::now();
    let mut unread = None;
    if tool.is_some() {
        let tools = tools.ok_or("its coding tool can't be reached from here")?;
        // What it has shown by now isn't its reply to this. A look that the scan had begun may be
        // saved first, and then this one, which is newer, isn't kept: look again.
        while let Some(run) = watched(store, id)? {
            match tools.status(id, &run, redactor, cancel) {
                Ok(now) => {
                    let printed = now.printed.clone();
                    looked(store, id, &run, Ok(now), now_ms, now_ms, u64::MAX)?;
                    if watched(store, id)?.is_none_or(|run| run.shown == printed) {
                        break;
                    }
                }
                Err(why) => {
                    unread = Some(format!(
                        "Where it stood before this couldn't be read, so a question or a result \
                         from just before may be missing: {why}"
                    ));
                    break;
                }
            }
        }
    }
    let told = update(store, id, |job, task| {
        let was = (job.clone(), task.clone());
        may(job, task)?;
        // It asked this just now, so `say` can't be the answer. The news stays until a turn of the
        // asker's has finished with it: this one may fail, or be another chat's.
        if news_n.is_some_and(|n| n != job.news_n)
            && let Some(question) = &job.question
        {
            let asks = match &job.news {
                Some(news) => news.text.clone(),
                None => format!("It asks: {question}"),
            };
            // A sub-agent or another job may keep it to itself.
            let task = job_in(&ctx.session_id);
            let speaks = ctx.subagent_depth == 0 && task.is_none_or(|id| id.starts_with("wake-"));
            job.refused = Some(Refused {
                session: ctx.session_id.clone(),
                news_n: job.news_n,
                speaks_to_asker: speaks && chat == job.asker,
            });
            let asks = job.for_chat(&chat, asks);
            return Ok(Err(format!("{} {asks}", job.refusal(id))));
        }
        let refused = job.refused.take();
        let knows = refused.is_some_and(|r| r.session == ctx.session_id && r.news_n == job.news_n);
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
        let mut result = job.news.take().and_then(|n| match n.kind {
            Kind::Ended => Some(n.text),
            Kind::Asks if knows => None,
            Kind::Asks => Some(format!(
                "{}\nIf you hadn't read that when you said this, see whether it is answered.",
                n.text
            )),
            Kind::Quiet => None,
        });
        job.done = false;
        // `how_it_ended` hides the keys in what one that stopped early wrote, and says it is kept.
        let early = job.ended.as_ref().filter(|ended| ended.stopped.is_some());
        if let Some(wrote) = early.map(|ended| ended.text.clone()) {
            job.keep_hidden(&wrote);
        }
        if let Some(tool) = &mut job.tool {
            // Saved before it is told, so a restart in between can't leave it working unseen.
            tool.told += 1;
            result = result.or(job.ended.as_ref().map(how_it_ended));
            result = match (result, tool.unheard.take()) {
                (Some(new), Some(old)) if !new.contains(&old) => Some(format!("{new}\n\n{old}")),
                (new, old) => new.or(old),
            };
            tool.unheard = result.clone();
            // The looks before this may have taken minutes.
            let looked_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(0);
            tool.busy_until_ms = busy_until(now_ms + looked_ms);
            (job.moved_ms, job.quiet, job.ended) = (now_ms, false, None);
            (task.status, task.enabled) = (TASK_WATCHING.into(), true);
        } else {
            job.said_n += 1;
            job.said.push(Said {
                n: job.said_n,
                text: words.into(),
                tried: false,
            });
        }
        let result = result.map(|text| job.for_chat(&chat, text));
        Ok(Ok(((next, result), was, (job.clone(), task.clone()))))
    })?;
    let ((next, result), was, set) = told.map_err(|asks| {
        format!("{asks}\nAnswer that with `say`, along with what you wanted to tell it.")
    })?;
    if let Some((run, tools)) = tool.as_ref().zip(tools) {
        let told = tools.run(id, run, Do::Say(words), cancel);
        let clear = matches!(&told, Err(e) if !e.cut_off);
        // What it had done until now goes back with the answer to this, or stays as it was.
        let (cancelled, kept) = update(store, id, |job, task| {
            let kept = clear && *job == set.0 && *task == set.1;
            if kept {
                (*job, *task) = was;
            } else if let Some(tool) = &mut job.tool {
                (tool.unheard, tool.busy_until_ms) = (None, 0);
                tool.to_stop |= task.status == "cancelled" && !clear;
            }
            Ok((task.status == "cancelled", kept))
        })?;
        let until_now = match result.as_ref().filter(|_| !kept) {
            Some(result) => format!("\nUntil now: {result}"),
            None => String::new(),
        };
        if cancelled && !clear {
            let how = run_stop(store, now_ms, tools, id, run, &CancelToken::new());
            return Err(format!(
                "Job `{id}` was cancelled while it was told this, and {how}.{until_now}"
            ));
        }
        if let Err(e) = told {
            let why = redactor.redact(&e.why);
            return Err(match e.cut_off {
                true => format!(
                    "It may have been told or not: {why}. You are woken when it has news. \
                     `list_scheduled_tasks` with this `id` has what it shows, so look there before \
                     you say it again.{}{until_now}",
                    unread.map_or_else(String::new, |why| format!("\n{why}"))
                ),
                false => format!("Not told. {why}{until_now}"),
            });
        }
    }
    let mut told = json!({
        "told": id,
        "next": format!("{next} You are woken again when it has news."),
    });
    if let Some(result) = result {
        told["until_now"] = json!(result);
    }
    if let Some(why) = unread {
        told["unread"] = json!(why);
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
    /// What it wrote, `None` when that is only in its history.
    pub text: Option<&'a str>,
    /// Why it stopped, `None` when it finished.
    pub stopped: Option<String>,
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
        job.seen = seen;
        if went.again {
            job.stuck = went.stopped;
            return Ok(());
        }
        job.stuck = None;
        // A turn picked up after a restart may never have shown it what it was told since, so only
        // what its history shows is dropped, and the rest starts it again.
        job.said.retain(|s| heard(&history, id, s.n) != Some(true));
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
        job.ended = Some(ending(turn, went.text, stopped));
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
        let to_stop = job.tool.clone().filter(|run| run.to_stop);
        // A try that is over is still read with the others, until they have all been told of.
        if job.done && job.group.is_none() && to_stop.is_none() {
            continue;
        }
        let task = arc.get_scheduled_task(&rec.id)?;
        if task
            .as_ref()
            .is_some_and(|t| elsewhere(t.body.machine_id.as_deref()))
        {
            continue;
        }
        if let Some(run) = to_stop {
            scan.tools.push((rec.id.clone(), run));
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
                if let Some(tool) = &mut rows[i].job.tool {
                    tool.unheard = None;
                }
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
    Ok(())
}

/// What a job wrote for itself before it was over, its links' keys hidden.
fn without_keys(text: &str) -> String {
    let shown = ouro_core::redact::hide_link_keys(text);
    let how = if shown == text { "" } else { WHOLE_NOTE };
    shown + how
}

/// How to read a link in what a job asks, or its coding tool shows or prints, in another chat.
pub(crate) const WHOLE_JOB: &str = "Where a job's question, or what its coding tool shows or \
    prints, reads [REDACTED:link-key], a link's key lets anyone in. In a list only the chat that \
    handed the job off sees it. What a reply of `hand_off` or `cancel_scheduled_task` hid is whole \
    in `wrote`, in `list_scheduled_tasks` with the job's `id`.";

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
        return save_step(arc, row, None);
    };
    let before = rec.body.clone();
    let task = &mut rec.body;
    if let Some(run) = &job.tool {
        if task.status != TASK_WATCHING {
            return Ok(());
        }
        if is_held(&row.id) || now_ms < run.busy_until_ms {
            return Ok(());
        }
        if run.handle.is_some() {
            scan.tools.push((row.id.clone(), run.clone()));
            return Ok(());
        }
        let why = format!(
            "the daemon stopped while `{}` was starting{}",
            run.name,
            maybe_runs(run)
        );
        if let Some(tool) = &mut job.tool {
            (tool.to_stop, tool.cut_off) = (true, true);
        }
        end(job, task, Some(why), String::new());
        let generation = rec.generation;
        return save_step(arc, row, Some(generation));
    }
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
            let still = works && now_ms.saturating_sub(since) >= quiet_after_ms;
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
/// which reads it itself, or one that was told by a refusal. While a `say` is under way it waits:
/// that takes the news over, or is refused by it.
fn wake(arc: &ArcStore, row: &mut Row, now_ms: u64, scan: &mut Scan) -> ouro_arc::Result<()> {
    let (Some(news), Some(task)) = (row.job.news.clone(), &row.task) else {
        return Ok(());
    };
    if is_held(&row.id) {
        return Ok(());
    }
    let trust = resolve_task_trust(&task.body);
    let hears = |session| turn_that_may_hear(arc, session, trust);
    if let Some(refused) = row.job.told_by_refusal() {
        if hears(refused) {
            return Ok(());
        }
        let woken = woken_in(arc, refused);
        if woken.as_ref().is_some_and(|task| task.status == "running") {
            return Ok(());
        }
        if sent_since_refused(arc, refused, &row.id, &row.job) {
            row.job.told();
            return save(arc, &[row], None);
        }
        // It failed. Run again, it would ask what this now tells in its place. One made to tell
        // something else still has that to tell.
        let asks = woken.filter(|task| asks_for(task, &row.id));
        if let Some(task) = asks.filter(|task| task.status == "active") {
            arc.cancel_scheduled_task(&task.id)?;
        }
    }
    if hears(&row.job.asker) {
        return Ok(());
    }
    let what = match news.kind {
        Kind::Asks => ASKS,
        Kind::Quiet => "A job you handed off has gone quiet",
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
        wake.target_sense = text(to, "sense").map(Into::into);
        wake.target_conversation_id = text(to, "conversation_id").map(Into::into);
    }
    row.job.told();
    save(arc, &[row], Some(&wake))?;
    scan.fired.push(wake.id);
    Ok(())
}

/// The reminder whose turn runs in `session`.
fn woken_in(arc: &ArcStore, session: &str) -> Option<ScheduledTask> {
    let id = job_in(session).filter(|id| id.starts_with("wake-"))?;
    Some(arc.get_scheduled_task(id).ok()??.body)
}

/// How the title of a reminder made for a job's question begins.
const ASKS: &str = "A job you handed off asks something";

/// Whether the reminder `task` was made for a question of job `id`.
fn asks_for(task: &ScheduledTask, id: &str) -> bool {
    let n = task
        .id
        .strip_prefix("wake-")
        .and_then(|t| t.strip_prefix(id));
    let n = n.and_then(|t| t.strip_prefix('-'));
    n.is_some_and(|n| n.parse::<u64>().is_ok()) && task.title.starts_with(ASKS)
}

/// Whether the reminder whose turn ran in `session`, made for a question of job `id`, wrote to the
/// asker's chat after the job's next question had refused it, which one that then failed may have
/// done. Any other turn may have written about something else, so the question is told again: twice
/// rather than never.
fn sent_since_refused(arc: &ArcStore, session: &str, id: &str, job: &HandOff) -> bool {
    let to = job.answer_to.as_ref();
    let to = to.and_then(|to| text(to, "sense").zip(text(to, "conversation_id")));
    let Some((sense, conversation)) =
        to.filter(|_| woken_in(arc, session).is_some_and(|task| asks_for(&task, id)))
    else {
        return false;
    };
    let (history, refusal) = (saved_history(arc, session), job.refusal(id));
    let refused = history.iter().position(|m| {
        m.content.iter().any(|b| {
            matches!(b, ContentBlock::ToolResult { content, is_error: true, .. }
                if content.starts_with(&refusal))
        })
    });
    refused.is_some_and(|at| {
        let sent = crate::deliveries(&history[at + 1..]);
        sent.iter().any(|sent| sent.is_to(sense, conversation))
    })
}

/// Whether a turn other than one in `session` was told the question of job `id` and asks it, or
/// has: one that runs, or whose reminder hasn't given up.
fn another_asks(arc: &ArcStore, session: &str, id: &str, job: &HandOff) -> bool {
    let refused = job.told_by_refusal().filter(|other| *other != session);
    if job.news.is_some() {
        return refused.is_some_and(|other| {
            turn_that_may_hear(arc, other, Trust::Stranger)
                || woken_in(arc, other).is_some_and(|task| task.status == "running")
                || sent_since_refused(arc, other, id, job)
        });
    }
    let woken = woken_in(arc, &format!("scheduled:wake-{id}-{}", job.news_n));
    let asks = woken.or_else(|| woken_in(arc, refused?));
    asks.is_none_or(|task| !matches!(task.status.as_str(), "failed" | "cancelled"))
}

/// Whether the model has answered since `history` showed the text beginning with `head`; `None`
/// when it doesn't show it.
fn answered(history: &[Message], head: &str) -> Option<bool> {
    answered_since(history, |text| text.starts_with(head))
}

fn answered_since(history: &[Message], shows: impl Fn(&str) -> bool) -> Option<bool> {
    answered_block(
        history,
        |b| matches!(b, ContentBlock::Text { text, .. } if shows(text)),
    )
}

/// The same for the news of `job`, which the error of a refused `say` shows too.
fn answered_news(history: &[Message], id: &str, job: &HandOff) -> Option<bool> {
    let (head, refusal) = (job.head(id), job.refusal(id));
    answered_block(history, |b| match b {
        ContentBlock::Text { text, .. } => text.starts_with(&head),
        ContentBlock::ToolResult {
            content, is_error, ..
        } => *is_error && content.starts_with(&refusal),
        _ => false,
    })
}

fn answered_block(history: &[Message], shows: impl Fn(&ContentBlock) -> bool) -> Option<bool> {
    let mut rest = history
        .iter()
        .skip_while(|m| m.role != Role::User || !m.content.iter().any(&shows));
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

type Running = HashMap<(PathBuf, String), Trust>;

/// The trust of the turns running in this process, by their bundle's database and session.
fn running_turns() -> MutexGuard<'static, Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let running = RUNNING.get_or_init(Mutex::default);
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn runs in `session` that may hear what a job with `trust` says.
fn turn_that_may_hear(arc: &ArcStore, session: &str, trust: Trust) -> bool {
    let turn = running_turns().get(&turn_key(arc, session)).copied();
    turn.is_some_and(|turn| turn >= trust)
}

/// A running turn's hold on the news of the jobs its chat handed off, and on what its own job is
/// told, until it is dropped.
pub(crate) struct InTurn<'a> {
    arc: &'a ArcStore,
    redactor: &'a SecretRedactor,
    key: (PathBuf, String),
    trust: Trust,
}

impl<'a> InTurn<'a> {
    pub(crate) fn begin(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        session: &str,
        trust: Trust,
    ) -> Self {
        let key = turn_key(arc, session);
        running_turns().insert(key.clone(), trust);
        Self {
            arc,
            redactor,
            key,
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
        running_turns().remove(&self.key);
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
                news.push(format!(
                    "{NEWS_PREFIX} the conversation this job came from tells you {mark}:\n{}",
                    said.text
                ));
            }
        }
    }
    for (id, _) in asked_here(arc, session, trust) {
        let held = is_held(&id);
        // Read after that, so a `say` that has just been refused shows here.
        let Some(job) = of(arc, &id) else { continue };
        if answered_news(history, &id, &job).is_some() {
            continue;
        }
        let (kind, text) = match (&job.news, &job.question) {
            // A `say` is under way, which this may refuse: then that turn is the one to ask.
            (Some(_), _) if held => continue,
            (Some(new), _) => (new.kind, new.text.clone()),
            (None, Some(question)) => (Kind::Asks, format!("It asks: {question}")),
            (None, None) => continue,
        };
        if kind != Kind::Asks || !another_asks(arc, session, &id, &job) {
            let said = job.body(&id, trust, kind, &text);
            news.push(format!("{}\n{said}", job.head(&id)));
        } else if answered(history, &job.aside_head(&id)).is_none() {
            news.push(job.aside(&id, &text));
        }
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
        if job.news.is_some() && answered_news(history, &id, &job) == Some(true) {
            let _ = update(arc, &id, |job, _| {
                if job.head(&id) == head {
                    job.told();
                }
                Ok(())
            });
        }
    }
}

/// The unfinished jobs handed off in `session`, or whose question refused it, that a turn with
/// `trust` may hear of.
fn asked_here(arc: &ArcStore, session: &str, trust: Trust) -> Vec<(String, HandOff)> {
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let jobs = jobs.filter_map(|rec| {
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
        if job.done || (job.asker != session && job.told_by_refusal() != Some(session)) {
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
