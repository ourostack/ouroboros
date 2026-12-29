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

use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_WATCHING,
};
use ouro_core::exec::Answering;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    ContentBlock, Message, OsRng, Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust, random_hex,
};
use ouro_hands::CompositeTools;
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
    /// The `send_message` arguments that reach the person where they asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_to: Option<Value>,
    job: String,
    done_when: String,
    /// What the person wrote, letter for letter.
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<String>,
    /// Who asked for it and where, for a habit it makes. `None` when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<HabitOrigin>,
    /// Whose message it was handed off for. `None` when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    asked: Option<Asked>,
    /// When the turn that handed it off began. What the chat was told after that, the job may not
    /// know.
    since_ms: u64,
    /// How it ended last says what it did: it finished.
    finished: bool,
    /// When a turn of the asker read how it ended last, or its reminder was made.
    told_ms: u64,
    /// The reminder that tells them, which may still wait or fail.
    #[serde(skip_serializing_if = "Option::is_none")]
    told_by: Option<String>,
    /// The try whose news told how this one ended too, and the number of that news.
    #[serde(skip_serializing_if = "Option::is_none")]
    told_with: Option<(String, u32)>,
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
    /// How its last turn ended, until the asker has been told.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended: Option<Ended>,
    /// What the asker hasn't been told yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    news: Option<News>,
    /// The number of the newest piece of news.
    news_n: u32,
    /// Nothing is left to do or tell, unless it is told to go on.
    pub(crate) done: bool,
}

/// Whose message a job was handed off for, as [`Answering`] tells it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    /// The chat it belongs to, when a side turn handed the job off.
    #[serde(skip_serializing_if = "Option::is_none")]
    chat: Option<String>,
    /// Who in a group wrote it, empty when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    writers: Vec<String>,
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
    fn tell(&mut self, kind: Kind, text: String) {
        self.news_n += 1;
        self.news = Some(News { kind, text });
    }

    /// The news has reached the asker, or is on its way in a reminder of its own.
    fn told(&mut self) -> bool {
        let ended = self.news.take().is_some_and(|n| n.kind == Kind::Ended);
        if ended {
            self.done = true;
            self.ended = None;
        }
        ended
    }

    /// The conversation it was handed off in.
    fn chat(&self) -> &str {
        let chat = self.asked.as_ref().and_then(|asked| asked.chat.as_ref());
        chat.unwrap_or(&self.asker)
    }

    /// `message` as one that acts for whoever asked for the job, in the chat they asked in.
    fn acting(&self, message: Answering) -> Answering {
        let asked = self.asked.as_ref();
        let by = asked.map_or_else(|| Some(String::new()), |asked| asked.by.clone());
        message
            .sent_by(by)
            .written_by(asked.map_or(&[][..], |asked| &asked.writers))
            .beside(self.chat().into())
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

/// `message`, answered in `session`, as the turn there acts on it: a job for the chat that handed it
/// off, as does the wake that tells of one. Also since when that job may have missed what its chat
/// was told.
pub(crate) fn acting(arc: &ArcStore, session: &str, message: Answering) -> (Answering, u64) {
    let Some(id) = job_in(session) else {
        return (message, u64::MAX);
    };
    if let Some(job) = of(arc, id) {
        return (job.acting(message).for_job(id), job.since_ms);
    }
    match of_wake(id).and_then(|id| of(arc, id)) {
        // What it orders itself, the chat hears of only if it gets through.
        Some(job) => (job.acting(message).for_job(id), job.since_ms),
        // Whose reminder it is isn't known.
        None => (message.sent_by(Some(String::new())), 0),
    }
}

/// The job that the wake `id` tells of.
pub(crate) fn of_wake(id: &str) -> Option<&str> {
    let (job, _) = id.strip_prefix("wake-")?.rsplit_once('-')?;
    job.starts_with(PREFIX).then_some(job)
}

/// When the chat that handed job `id` off was told that it finished, if that was after `since_ms`.
/// For a wake, when it got through. Where there is no chat to tell, what a job did itself, its
/// `own`, is never told, and what it was shown counts as known once its wake ran.
pub(crate) fn told(arc: &ArcStore, id: &str, since_ms: u64, own: bool) -> Option<u64> {
    let at_ms = match of(arc, id) {
        Some(job) if !job.finished => None,
        Some(job) => {
            let teller = match &job.told_with {
                // Its news since then doesn't say how this one ended.
                Some((id, n)) => of(arc, id).filter(|with| with.news_n == *n)?,
                None => job,
            };
            match &teller.told_by {
                Some(wake) => got_through(arc, wake, teller.told_ms, own),
                None => Some(teller.told_ms),
            }
        }
        None => got_through(arc, id, 0, own),
    }?;
    (at_ms > 0 && at_ms >= since_ms).then_some(at_ms)
}

/// When `wake` reached its chat. One long gone, made at `made_ms`, counts as having done so.
fn got_through(arc: &ArcStore, wake: &str, made_ms: u64, own: bool) -> Option<u64> {
    let Some(task) = arc.get_scheduled_task(wake).ok()? else {
        return Some(made_ms);
    };
    let task = task.body;
    if task.status != "completed" || (own && task.target_sense.is_none()) {
        return None;
    }
    let receipt = arc.latest_habit_receipt(wake).ok().flatten();
    let ended = receipt.map(|r| r.settled_ms.unwrap_or(r.ran_at_ms));
    ended.or(task.last_run_ms)
}

/// Whether something at work may have missed what `chat` was told at `told_ms`: a job it handed
/// off, the wake of one, or any turn, whose chat isn't known here.
pub(crate) fn may_have_missed(arc: &ArcStore, chat: &str, told_ms: u64) -> bool {
    let began_before = |(db, since_ms): &(PathBuf, u64)| db == arc.path() && *since_ms <= told_ms;
    if readings().iter().any(began_before) {
        return true;
    }
    let at_work = |job: &HandOff| {
        let wake = job.told_by.as_deref();
        let wake = wake.and_then(|id| arc.get_scheduled_task(id).ok()?);
        !job.done || wake.is_some_and(|w| matches!(&*w.body.status, "active" | "running"))
    };
    let mut jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    jobs.any(|rec| {
        let job: HandOff = serde_json::from_value(rec.body).unwrap_or_default();
        job.since_ms <= told_ms && job.chat() == chat && at_work(&job)
    })
}

/// The turns that go by a history read earlier, each with its bundle's database and when it read
/// that.
fn readings() -> MutexGuard<'static, Vec<(PathBuf, u64)>> {
    static READINGS: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());
    READINGS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A turn that goes by the history it read at the start, until it is dropped.
pub(crate) struct Reading((PathBuf, u64));

impl Reading {
    /// To call before the history is read.
    pub(crate) fn begin(arc: &ArcStore, now_ms: u64) -> Self {
        let reading = (arc.path().to_path_buf(), now_ms);
        readings().push(reading.clone());
        Self(reading)
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let mut readings = readings();
        if let Some(at) = readings.iter().position(|r| *r == self.0) {
            readings.swap_remove(at);
        }
    }
}

/// `hand_off` from a turn that would give a habit it makes `origin` and answers what was `asked`.
/// The jobs keep both.
struct HandingOff {
    origin: Option<HabitOrigin>,
    asked: Option<Asked>,
    /// When the turn began.
    since_ms: u64,
    store: Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
}

/// `tools`, with a job handed off through them keeping `origin` and whose `message` it is for. The
/// turn knows what its chat was told until `since_ms`.
pub(crate) fn asked_by(
    origin: Option<HabitOrigin>,
    message: Option<&Answering>,
    since_ms: u64,
    store: &Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    let asked = message.map(|m| Asked {
        chat: m.chat().map(Into::into),
        by: m.asker().map(Into::into),
        writers: m.askers().to_vec(),
    });
    if origin.is_none() && asked.is_none() {
        return tools;
    }
    let handing = HandingOff {
        origin,
        asked,
        since_ms,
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
            // The job runs without them too: only who asked would be missing.
            let _ = update(&self.store, id, |job, _| {
                job.origin.clone_from(&self.origin);
                job.asked.clone_from(&self.asked);
                job.since_ms = self.since_ms;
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
        (false, true, false) => say(store, input, ctx),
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
            answer_to: answer_to.clone(),
            job: job.into(),
            done_when: done_when.into(),
            words: words.map(Into::into),
            since_ms: now_ms,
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
    Ok(json!({
        "handed_off": ids,
        "next": format!(
            "It works on its own now. You are woken once each when it ends, asks something or goes \
             quiet, {back}, so don't wait for it or look in on it. Tell the person you're on it."
        ),
    }))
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
        });
        job.done = false;
        // Nothing has told of what it does from here on.
        job.finished = false;
        (job.told_ms, job.told_by, job.told_with) = (0, None, None);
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

/// How a turn of a handed-off job went, kept before its task is settled so a restart between the
/// two loses nothing.
pub(crate) struct Went<'a> {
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
    let text = went.text.filter(|t| !t.trim().is_empty());
    let text = text.map_or_else(|| last_text(&history), Into::into);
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
        job.ended = Some(Ended { stopped, text });
        Ok(())
    })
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
        if let Err(e) = step(arc, row, now_ms, quiet_after_ms, scan) {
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
        let told_with = (rows[at].id.clone(), rows[at].job.news_n);
        for i in tries {
            let job = &mut rows[i].job;
            job.group = None;
            job.finished = job.ended.as_ref().is_some_and(|e| e.stopped.is_none());
            job.told_with = (i != at).then(|| told_with.clone());
            if i != at {
                rows[i].job.done = true;
                rows[i].job.ended = None;
            }
        }
        // Together, so no try is told of twice or lost.
        let rows: Vec<&Row> = rows.iter().filter(|r| r.job != r.kept).collect();
        save(arc, &rows, None)?;
        return self::scan(arc, now_ms, quiet_after_ms, scan);
    }
    for row in &mut rows {
        if let Err(e) = wake(arc, row, now_ms, scan) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
        }
    }
    Ok(())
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
             wrote:\n{text}"
        ),
    }
}

/// Moves one job on by what its task and its history show now, and keeps that.
fn step(
    arc: &ArcStore,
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
            let still = works && now_ms.saturating_sub(since) >= quiet_after_ms;
            if still && !job.quiet && job.question.is_none() {
                job.quiet = true;
                let minutes = now_ms.saturating_sub(since) / 60_000;
                let why = job.stuck.as_ref().map_or_else(
                    || "It may be in one long step, or stuck.".to_string(),
                    |why| format!("Its last try failed ({why}), and it will be tried again."),
                );
                let wrote = last_text(&saved_history(arc, &session));
                let wrote = match wrote.trim() {
                    "" => String::new(),
                    wrote => format!(" The last thing it wrote:\n{wrote}"),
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
            job.ended = Some(Ended {
                stopped: (status == "failed").then(|| "its turn failed".into()),
                text: last_text(&saved_history(arc, &session)),
            });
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
    if row.job.told() {
        row.job.told_ms = now_ms;
        row.job.told_by = Some(wake.id.clone());
    }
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
    pub(crate) fn end(self, history: &[Message], finished: bool, now_ms: u64) {
        if finished {
            settle(self.arc, &self.key.1, self.trust, history, now_ms);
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
fn settle(arc: &ArcStore, session: &str, trust: Trust, history: &[Message], now_ms: u64) {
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
                if job.head(&id) == head && job.told() {
                    job.told_ms = now_ms;
                    job.told_by = None;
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
        if job.done || job.asker != session {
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
mod tests {
    use super::*;
    use ouro_arc::HabitReceipt;

    fn keep(arc: &ArcStore, id: &str, job: &HandOff) {
        arc.put_record(KIND_HAND_OFFS, id, &json!(job)).unwrap();
    }

    fn keep_wake(arc: &ArcStore, id: &str, status: &str, sense: Option<&str>) {
        let mut wake = arc.wake_task(id.into(), "t".into(), "p".into(), "friend", 1);
        wake.status = status.into();
        wake.last_run_ms = Some(50);
        wake.target_sense = sense.map(Into::into);
        arc.put_record(KIND_SCHEDULED_TASKS, id, &json!(wake))
            .unwrap();
    }

    #[test]
    fn a_chat_was_told_once_the_wake_of_a_finished_job_got_through() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let job = |finished, told_by: &str| HandOff {
            finished,
            told_ms: 40,
            told_by: Some(told_by.into()),
            ..HandOff::default()
        };
        for (status, sense, at) in [
            ("completed", Some("teams"), Some(50)),
            ("completed", None, None),
            ("active", Some("teams"), None),
            ("running", Some("teams"), None),
            ("rested", Some("teams"), None),
            ("failed", Some("teams"), None),
            ("cancelled", Some("teams"), None),
        ] {
            let id = format!("handoff-{status}-{}", sense.is_some());
            let wake = format!("wake-{id}-1");
            keep_wake(&arc, &wake, status, sense);
            keep(&arc, &id, &job(true, &wake));
            assert_eq!(told(&arc, &id, 0, true), at, "{id}");
            // What the wake did itself, the chat knows then too.
            assert_eq!(told(&arc, &wake, 0, true), at, "{wake}");
        }
        let id = "handoff-completed-true";
        assert_eq!(told(&arc, id, 50, true), Some(50));
        assert_eq!(told(&arc, id, 51, true), None, "it learned of it later");
        keep(
            &arc,
            "handoff-other",
            &job(false, "wake-handoff-completed-true-1"),
        );
        assert_eq!(told(&arc, "handoff-other", 0, true), None, "it failed");
        keep(&arc, "handoff-old", &job(true, "wake-long-gone"));
        assert_eq!(told(&arc, "handoff-old", 0, true), Some(40));
        // Its news came with another try's.
        let with = HandOff {
            finished: true,
            told_with: Some((id.into(), 0)),
            ..HandOff::default()
        };
        keep(&arc, "handoff-with", &with);
        assert_eq!(told(&arc, "handoff-with", 0, true), Some(50));
        let with = HandOff {
            told_with: Some((id.into(), 1)),
            ..with
        };
        keep(&arc, "handoff-with", &with);
        assert_eq!(told(&arc, "handoff-with", 0, true), None, "other news");
        // Where nobody can be told, what it was shown still counts as known.
        assert_eq!(told(&arc, "handoff-completed-false", 0, false), Some(50));
        // Handed to a busy chat at 60, and sent there at 90.
        let wake = format!("wake-{id}-1");
        let mut receipt =
            HabitReceipt::new("r", &wake, "scheduled_task", 60, "completed", 0, "", false);
        receipt.settled_ms = Some(90);
        arc.record_habit_receipt(&receipt).unwrap();
        assert_eq!(told(&arc, id, 0, true), Some(90));
    }

    #[test]
    fn work_that_began_before_the_chat_was_told_may_have_missed_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let other = ArcStore::open_bundle(other.path()).unwrap();
        let turn = Reading::begin(&arc, 10);
        assert!(may_have_missed(&arc, "teams:c", 10));
        assert!(!may_have_missed(&arc, "teams:c", 9), "it began later");
        assert!(!may_have_missed(&other, "teams:c", 10), "another agent's");
        drop(turn);
        assert!(!may_have_missed(&arc, "teams:c", 10));
        let mut job = HandOff {
            asker: "teams:c".into(),
            since_ms: 10,
            ..HandOff::default()
        };
        keep(&arc, "handoff-1", &job);
        assert!(may_have_missed(&arc, "teams:c", 10));
        assert!(!may_have_missed(&arc, "teams:c", 9));
        assert!(!may_have_missed(&arc, "teams:other", 10));
        // Over, but its wake has yet to run.
        (job.done, job.told_by) = (true, Some("wake-handoff-1-1".into()));
        keep(&arc, "handoff-1", &job);
        for (status, missed) in [("active", true), ("running", true), ("completed", false)] {
            keep_wake(&arc, "wake-handoff-1-1", status, Some("teams"));
            assert_eq!(may_have_missed(&arc, "teams:c", 10), missed, "{status}");
        }
    }

    #[test]
    fn a_wake_acts_for_who_asked_for_the_job_and_another_reminder_for_nobody_known() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let job = HandOff {
            asker: "teams:group#side".into(),
            asked: Some(Asked {
                chat: Some("teams:group".into()),
                by: Some("nora".into()),
                writers: Vec::new(),
            }),
            since_ms: 7,
            ..HandOff::default()
        };
        keep(&arc, "handoff-1-ab", &job);
        let old = HandOff {
            asker: "teams:group".into(),
            ..HandOff::default()
        };
        keep(&arc, "handoff-2-cd", &old);
        for (session, chat, by, job, since) in [
            ("handoff-1-ab", Some("teams:group"), "nora", true, 7),
            ("wake-handoff-1-ab-3", Some("teams:group"), "nora", true, 7),
            ("handoff-2-cd", Some("teams:group"), "", true, 0),
            ("water-the-plants", None, "", false, 0),
        ] {
            let message = Answering::new("m").sent_by(Some("kit".into()));
            let (message, since_ms) = acting(&arc, &format!("scheduled:{session}"), message);
            assert_eq!(message.chat(), chat, "{session}");
            assert_eq!(message.asker(), Some(by), "{session}");
            assert_eq!(message.job(), job.then_some(session), "{session}");
            assert_eq!(since_ms, since, "{session}");
        }
        let message = Answering::new("m").sent_by(Some("kit".into()));
        let (message, since_ms) = acting(&arc, "teams:group", message);
        assert_eq!((message.asker(), since_ms), (Some("kit"), u64::MAX));
    }
}
