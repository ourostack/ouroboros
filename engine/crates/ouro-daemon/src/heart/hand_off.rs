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
    BeforeChange, CancelToken, ContentBlock, Message, OsRng, Pause, Role, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::now::{NEWS_PREFIX, gist};
use ouro_sense_host::control::{WaitWord, wait_word};
use ouro_sense_host::host::Host;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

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
    /// What they wrote that has it stand still where it is, until it may go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) held: Option<String>,
    /// How often they had it stand still or go on, and up to where its chat has been told.
    holds: u32,
    holds_told: u32,
    /// How often they said to wait, also while it stood still already.
    waits: u32,
    /// The place in the journal of the newest message that said to wait or to go on.
    held_seq: u64,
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

    /// How word that it stands still, or goes on again, begins.
    fn hold_head(&self, id: &str) -> String {
        let what = match self.held {
            Some(_) => "stands still",
            None => "goes on again",
        };
        format!(
            "{NEWS_PREFIX} a job you handed off {what} (`{id}`, hold {}).",
            self.holds
        )
    }

    /// What its chat reads after [`Self::hold_head`].
    fn hold_body(&self, id: &str) -> String {
        let job = &self.job;
        let Some(words) = &self.held else {
            return format!("They let it go on, so it does, from where it was. The job: {job}");
        };
        let command = if cfg!(windows) {
            "A command or a call to a service that it had begun"
        } else {
            "A command it was running is frozen. A call to a service that it had begun, or a \
             command it left running in the background,"
        };
        format!(
            "They wrote: {words}\nSo it starts nothing more, and what it has done is kept. \
             {command} still ends by itself.\nThe job: {job}\nTell them in a few words that it \
             waits, and ask what they want if they haven't said. `hand_off` {} lets it go on from \
             where it is. Any other `say` ends its frozen command, and it reads that before it \
             goes on. `cancel_scheduled_task` ends the job.",
            json!({"id": id, "say": "go on"})
        )
    }

    /// Whether the friend with id `friend` asked for it.
    fn asked_for_by(&self, friend: &str) -> bool {
        let Some(HabitOrigin::Requested { by, .. }) = &self.origin else {
            return false;
        };
        by == friend || by.ends_with(&format!("(friend_id: {friend})"))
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
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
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
             write to them yourself. Make it the whole result. If one of your own tools failed, or \
             left out something this needed, report it with report_friction even if you found a \
             way round it, and say so in the result. When you can't go on without an answer, \
             call `hand_off` with `ask` and end your turn: the answer starts you again \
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
    let waits_for = asks::waits_for(store, id, now_ms).unwrap_or_default();
    let word = wait_word(words, "");
    let mut heard = one_word_at_a_time();
    let was_held = stands_still(store, id);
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
        // To one that asked something, or is over, the same words are an answer or more to do.
        let works = job.question.is_none() && job.ended.is_none() && !job.done;
        // Whoever says it here knows it, so its chat needs no word of it.
        job.holds_told = job.holds;
        if works && word == Some(WaitWord::Wait) {
            job.held.get_or_insert_with(|| words.into());
            job.waits += 1;
            let next = if cfg!(windows) {
                "It starts nothing more, and what it has done is kept. A command it had begun \
                 still ends by itself. `say` with \"go on\" lets it go on from there."
            } else {
                "It stands still where it is, and what it has done is kept. `say` with \"go on\" \
                 lets it go on from there."
            };
            return Ok((next, None));
        }
        job.held = None;
        job.moved_ms = if was_held { now_ms } else { job.moved_ms };
        if works && was_held && word == Some(WaitWord::GoOn) {
            return Ok(("It goes on from where it was.", None));
        }
        let next = match (&job.question, task.status.as_str()) {
            _ if was_held && waits_for.is_none() => {
                "It stood still. A command it was in is ended, and it reads this before it goes on."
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
        job.said.push(Said {
            n: job.said_n,
            text: words.into(),
            tried: false,
        });
        // What comes of it now is told afresh.
        (job.done, job.ended) = (false, None);
        Ok((next, result.map(|n| n.text)))
    })?;
    forget_unsaved(store, id, &mut heard);
    if was_held && word != Some(WaitWord::GoOn) && word != Some(WaitWord::Wait) {
        end_commands(store, id);
    }
    keep_pace_now(store, id, &mut heard);
    drop(heard);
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
        rows[at].job.tell(Kind::Ended, text);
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
        let was_held = job.held.take().is_some() || is_frozen(arc, &row.id);
        save_step(arc, row, None)?;
        if was_held {
            let_go_ended(arc, &row.id);
        }
        return Ok(());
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
            let works = job.held.is_none() && (task.status == "running" || job.stuck.is_some());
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
        _ if asks => {
            let open = asks::unasked(arc, &row.id, now_ms)?;
            if open.is_none() {
                // They answered before the asker heard of it.
                job.news.take_if(|n| n.kind == Kind::Waits);
            }
            if let Some(cp) = open.filter(|cp| job.asked.as_ref() != Some(&cp.id)) {
                let tool = redactor.redact(&cp.tool_call.name);
                let left = cp.expires_at_ms.saturating_sub(now_ms).div_ceil(60_000);
                let text = format!(
                    "It waits for approval to run `{tool}` within {left} min, and nobody can be \
                     asked for that where it was handed off. Without a yes it stops."
                );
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
            (job.quiet, job.stuck, job.ended, job.asked) = (false, None, None, None);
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
                "failed" if asks::ran_out(arc, &row.id, job.began_ms, job.asked.as_deref())? => {
                    Some("the time for a yes ran out before what it asked for could run")
                }
                "failed" if job.asked.is_some() => {
                    Some("it went on after they had answered, and that turn failed")
                }
                "failed" => Some("its turn failed"),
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
        wake.target_sense = text(to, "sense").map(Into::into);
        wake.target_conversation_id = text(to, "conversation_id").map(Into::into);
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

/// What a job's turn has read, and what tells that the daemon stops.
type Heeds = (Arc<AtomicU64>, CancelToken);

/// A turn that runs, for the jobs of its chat.
struct RunningTurn {
    turn: CancelToken,
    trust: Trust,
    /// It goes on after an answer to what it asked, or after the time for one.
    goes_on: bool,
    /// What one that [heeds its chat](InTurn::heeds_its_chat) has read.
    heeds: Option<Heeds>,
    /// Stands it still where it is, with its sub-agents.
    pause: Arc<Pause>,
}

type Pauses = HashMap<(PathBuf, String), Vec<Weak<Pause>>>;

/// What stands each session's turns still. One stays for as long as anything heeds it: a sub-agent
/// can outlive a turn that was left behind for dead.
fn pauses() -> MutexGuard<'static, Pauses> {
    static PAUSES: OnceLock<Mutex<Pauses>> = OnceLock::new();
    let pauses = PAUSES.get_or_init(Mutex::default);
    pauses.lock().unwrap_or_else(PoisonError::into_inner)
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
fn turn_that_may_hear(arc: &ArcStore, session: &str, trust: Trust) -> bool {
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

/// Those of all turns that run in `session`. One left behind for dead may still have a command.
fn pauses_of(arc: &ArcStore, session: &str) -> Vec<Arc<Pause>> {
    let pauses = pauses();
    let all = pauses.get(&turn_key(arc, session)).into_iter().flatten();
    all.filter_map(Weak::upgrade).collect()
}

/// The newest word heard in a chat or by a job.
#[derive(Default)]
struct Newest {
    /// Its place in the journal.
    seq: u64,
    unsaved: Option<Unsaved>,
    /// [`look_again`] is about to.
    looks: bool,
}

/// A word that a job heard and couldn't save. It counts all the same.
struct Unsaved {
    word: WaitWord,
    words: String,
    seq: u64,
    at_ms: u64,
}

type Words = HashMap<(PathBuf, String), Newest>;

/// Held while a word is saved and done, so that no turn that begins meanwhile acts on the record
/// from before it.
fn one_word_at_a_time() -> MutexGuard<'static, Words> {
    static WORDS: OnceLock<Mutex<Words>> = OnceLock::new();
    let words = WORDS.get_or_init(Mutex::default);
    words.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Has the running turn of job `id` stand still or go on, whichever its record says.
fn keep_pace(arc: &ArcStore, id: &str) {
    keep_pace_now(arc, id, &mut one_word_at_a_time());
}

/// [`keep_pace`] for who already has the `words`.
fn keep_pace_now(arc: &ArcStore, id: &str, words: &mut Words) {
    if let Some(word) = save_unsaved(arc, id, words) {
        stand_or_go(arc, id, word == WaitWord::Wait);
        return look_again(arc, id, words);
    }
    if pauses_of(arc, &format!("scheduled:{id}")).is_empty() {
        return;
    }
    let held = || -> ouro_arc::Result<Option<bool>> {
        let rec = arc.get_record(KIND_HAND_OFFS, id)?;
        let job = rec.and_then(|rec| serde_json::from_value::<HandOff>(rec.body).ok());
        Ok(job.map(|job| job.held.is_some()))
    };
    // Another word can be saved between the look and what is done about it.
    let mut last = None;
    loop {
        let still = match held() {
            Ok(Some(still)) if last != Some(still) => still,
            Ok(_) => return,
            // It would stand still for good if nobody looked again.
            Err(_) => return look_again(arc, id, words),
        };
        stand_or_go(arc, id, still);
        last = Some(still);
    }
}

/// Has the running turn of job `id` stand still, or go on.
fn stand_or_go(arc: &ArcStore, id: &str, still: bool) {
    for pause in pauses_of(arc, &format!("scheduled:{id}")) {
        match still {
            true => pause.pause(),
            false => pause.carry_on(),
        }
    }
}

/// Saves the word that job `id` heard and couldn't save. Returns it when it still can't.
fn save_unsaved(arc: &ArcStore, id: &str, words: &mut Words) -> Option<WaitWord> {
    let newest = words.get_mut(&turn_key(arc, &format!("scheduled:{id}")))?;
    let left = newest.unsaved.take()?;
    let word = (left.word, left.words.as_str(), left.seq);
    if save_word(arc, id, word, left.at_ms).is_ok() {
        return None;
    }
    let word = left.word;
    newest.unsaved = Some(left);
    Some(word)
}

/// Something newer has overtaken the word job `id` couldn't save.
fn forget_unsaved(arc: &ArcStore, id: &str, words: &mut Words) {
    if let Some(newest) = words.get_mut(&turn_key(arc, &format!("scheduled:{id}"))) {
        newest.unsaved = None;
    }
}

/// Has [`keep_pace`] look once more at the record of job `id`, which couldn't be read or written.
fn look_again(arc: &ArcStore, id: &str, words: &mut Words) {
    let key = turn_key(arc, &format!("scheduled:{id}"));
    let newest = words.entry(key.clone()).or_default();
    if newest.looks {
        return;
    }
    let (arc, id) = (arc.clone(), id.to_owned());
    let look = move || {
        std::thread::sleep(Duration::from_secs(1));
        let mut words = one_word_at_a_time();
        words.entry(key).or_default().looks = false;
        // An agent that was removed has nothing left to save.
        if arc.path().exists() {
            keep_pace_now(&arc, &id, &mut words);
        }
    };
    let looks = std::thread::Builder::new()
        .name("ouro-job-pace".into())
        .spawn(look);
    newest.looks = looks.is_ok();
}

/// Ends the command job `id` is in.
fn end_commands(arc: &ArcStore, id: &str) {
    for pause in pauses_of(arc, &format!("scheduled:{id}")) {
        pause.stop_commands();
    }
}

/// Ends the frozen command of job `id`, which is over, so that its turn can end.
fn let_go_ended(arc: &ArcStore, id: &str) {
    end_commands(arc, id);
    keep_pace(arc, id);
}

/// Job `id` was cancelled: one that stood still ends now, without its command going on.
pub(crate) fn cancelled(arc: &ArcStore, id: &str) {
    forget_unsaved(arc, id, &mut one_word_at_a_time());
    if stands_still(arc, id) {
        let _ = update(arc, id, |job, _| Ok(job.held = None));
        let_go_ended(arc, id);
    }
}

fn stands_still(arc: &ArcStore, id: &str) -> bool {
    of(arc, id).is_some_and(|job| job.held.is_some()) || is_frozen(arc, id)
}

/// Whether a running turn of job `id` stands still, whatever its record says.
fn is_frozen(arc: &ArcStore, id: &str) -> bool {
    let pauses = pauses_of(arc, &format!("scheduled:{id}"));
    pauses.iter().any(|pause| pause.is_paused())
}

/// The number of the newest wait that the job in `session` stands still for, for [`may_go_on`].
pub(crate) fn hold_of(arc: &ArcStore, session: &str) -> Option<u32> {
    let id = session.strip_prefix("scheduled:")?;
    if save_unsaved(arc, id, &mut one_word_at_a_time()).is_some() {
        return None;
    }
    let job = of(arc, id)?;
    job.held.is_some().then_some(job.waits)
}

/// The job whose own session is `session`.
fn job_of_session(session: &str) -> Option<&str> {
    let id = session.strip_prefix("scheduled:")?;
    is_of_one(id).then_some(id)
}

/// They said yes to what the job in `session` asks to do when `wait` was their newest. One that
/// came since is newer than their yes, and stays.
pub(crate) fn may_go_on(arc: &ArcStore, session: &str, wait: u32) {
    let Some(id) = job_of_session(session) else {
        return;
    };
    let mut words = one_word_at_a_time();
    if save_unsaved(arc, id, &mut words).is_none() {
        let _ = update(arc, id, |job, _| {
            if job.waits == wait && job.held.take().is_some() {
                job.holds += 1;
            }
            Ok(())
        });
    }
    keep_pace_now(arc, id, &mut words);
}

/// The message at `seq` in the journal said yes to what the job in `session` asks to do.
pub(crate) fn heard_yes(arc: &ArcStore, session: &str, seq: u64, now_ms: u64) {
    if let Some(id) = job_of_session(session) {
        job_heard(arc, id, (WaitWord::GoOn, "", seq), now_ms);
    }
}

/// A message in `session` said nothing but `word`, in `words`, and nobody has read it yet: the
/// jobs its chat handed off stand still or go on at once. In a group, only those `asker` asked
/// for. By its place in the journal, `seq`, one older than what a job already heard changes
/// nothing. Returns how many did.
pub(crate) fn heard_word(
    arc: &ArcStore,
    (session, trust): (&str, Trust),
    asker: Option<&str>,
    (word, words, seq): (WaitWord, &str, u64),
    now_ms: u64,
) -> usize {
    let wait = word == WaitWord::Wait;
    if asker.is_none() {
        let mut words = one_word_at_a_time();
        let newest = words.entry(turn_key(arc, session)).or_default();
        // The chat's own turn is the one that answers, so it can't stand still.
        if wait && seq > newest.seq {
            for turn in pauses_of(arc, session) {
                turn.stop_commands();
            }
        }
        newest.seq = seq.max(newest.seq);
    }
    let jobs = asked_here(arc, session, trust).into_iter();
    let jobs = jobs.filter(|(_, job)| asker.is_none_or(|friend| job.asked_for_by(friend)));
    // One that asked something does nothing until it has its answer.
    let jobs = jobs.filter(|(_, job)| job.ended.is_none() && (!wait || job.question.is_none()));
    jobs.filter(|(id, _)| job_heard(arc, id, (word, words, seq), now_ms))
        .count()
}

/// [`heard_word`] for job `id`. Returns whether it stands still or goes on because of it.
fn job_heard(
    arc: &ArcStore,
    id: &str,
    (word, words, seq): (WaitWord, &str, u64),
    now_ms: u64,
) -> bool {
    let wait = word == WaitWord::Wait;
    let session = format!("scheduled:{id}");
    let mut heard = one_word_at_a_time();
    let newest = heard.entry(turn_key(arc, &session)).or_default();
    if newest.seq >= seq || of(arc, id).is_some_and(|job| job.held_seq >= seq) {
        return false;
    }
    newest.seq = seq;
    if wait {
        stand_or_go(arc, id, true);
    }
    let changed = save_word(arc, id, (word, words, seq), now_ms);
    newest.unsaved = changed.is_err().then(|| Unsaved {
        word,
        words: words.into(),
        seq,
        at_ms: now_ms,
    });
    match changed {
        Ok(_) => keep_pace_now(arc, id, &mut heard),
        Err(_) => {
            stand_or_go(arc, id, wait);
            look_again(arc, id, &mut heard);
        }
    }
    changed.unwrap_or(true)
}

/// Puts a word on the record of job `id`. Returns whether it stands still or goes on because of
/// it. One without a record has nothing to save.
fn save_word(
    arc: &ArcStore,
    id: &str,
    (word, words, seq): (WaitWord, &str, u64),
    now_ms: u64,
) -> Result<bool, String> {
    let wait = word == WaitWord::Wait;
    let saved = update(arc, id, |job, _| {
        // It may have ended, or heard a newer one, since anybody looked.
        if job.held_seq >= seq || (wait && (job.done || job.ended.is_some())) {
            return Ok(false);
        }
        job.held_seq = seq;
        job.waits += u32::from(wait);
        let changed = job.held.is_some() != wait;
        if changed {
            job.held = wait.then(|| words.into());
            job.holds += 1;
            job.moved_ms = now_ms;
        }
        Ok(changed)
    });
    match saved {
        Err(_) if is_gone(arc, id) => Ok(false),
        saved => saved,
    }
}

/// Whether job `id` surely has no record that can be changed.
fn is_gone(arc: &ArcStore, id: &str) -> bool {
    fn none<T: serde::de::DeserializeOwned>(arc: &ArcStore, kind: &str, id: &str) -> bool {
        arc.get_record(kind, id).is_ok_and(|rec| {
            rec.and_then(|rec| serde_json::from_value::<T>(rec.body).ok())
                .is_none()
        })
    }
    none::<HandOff>(arc, KIND_HAND_OFFS, id) || none::<ScheduledTask>(arc, KIND_SCHEDULED_TASKS, id)
}

/// A running turn's hold on the news of the jobs its chat handed off, and on what its own job is
/// told, until it is dropped.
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
        let pause = Arc::default();
        {
            let mut pauses = pauses();
            pauses.retain(|_, all| {
                all.retain(|pause| pause.strong_count() > 0);
                !all.is_empty()
            });
            let own = pauses.entry(key.clone()).or_default();
            own.push(Arc::downgrade(&pause));
        }
        let running = RunningTurn {
            turn: turn.clone(),
            trust,
            goes_on,
            heeds: None,
            pause,
        };
        running_turns()
            .entry(key.clone())
            .or_default()
            .push(running);
        // Only now, so that no word that comes meanwhile is missed.
        if let Some(id) = session.strip_prefix("scheduled:") {
            keep_pace(arc, id);
        }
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

    /// Has a job's turn change nothing while its chat has a message the chat's own turn isn't done
    /// with: what the person just wrote may be about this job. Words the chat then passes on are
    /// read before the next change. Nor does it change anything once the daemon is `stopping`.
    /// Any turn ends its commands, and a job's stands still, when they say so.
    pub(crate) fn heeds_its_chat(&self, cancel: &CancelToken, stopping: &CancelToken) {
        if let Some(turn) = (running_turns().get(&self.key))
            .and_then(|turns| turns.iter().find(|t| t.turn.shares_mailbox(&self.turn)))
        {
            cancel.heed_pause(&turn.pause);
        }
        if let Some(id) = self.key.1.strip_prefix("scheduled:") {
            if let Some(turn) = (running_turns().get_mut(&self.key))
                .and_then(|turns| turns.iter_mut().find(|t| t.turn.shares_mailbox(&self.turn)))
            {
                turn.heeds = Some((Arc::clone(&self.read), stopping.clone()));
            }
            heeds(
                self.arc,
                id,
                (Arc::clone(&self.read), stopping.clone()),
                cancel,
            );
        }
    }

    /// [`Self::heeds_its_chat`] for a job that goes on from `history` after a yes. What it was told
    /// while it waited is read before the calls that came with the one the yes allowed.
    pub(crate) fn heeds_its_chat_again(
        &self,
        history: &[Message],
        cancel: &CancelToken,
        stopping: &CancelToken,
    ) {
        if self.key.1.starts_with("scheduled:") && !self.news(history).is_empty() {
            self.read.store(u64::MAX, Ordering::SeqCst);
        }
        self.heeds_its_chat(cancel, stopping);
    }

    /// The news held for this turn that `history` doesn't show yet, to call at each step.
    pub(crate) fn news(&self, history: &[Message]) -> Vec<String> {
        // First, so that words which come meanwhile count as unread.
        if let Some(id) = self.key.1.strip_prefix("scheduled:")
            && let (Some(job), Ok(Some(task))) = (of(self.arc, id), self.arc.get_scheduled_task(id))
        {
            self.read.store(told(&job, &task.body), Ordering::SeqCst);
        }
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

/// Has a sub-agent that `turn` started from `session` stand still when that turn does, and heed
/// the job's chat as it does. It never sees what the job is told from then on, so after that it
/// changes nothing more.
pub(crate) fn sub_agent_heeds(
    arc: &ArcStore,
    session: &str,
    turn: &CancelToken,
    cancel: &CancelToken,
) {
    cancel.heed_pause_of(turn);
    let Some(id) = job_in(session) else { return };
    let key = turn_key(arc, &format!("scheduled:{id}"));
    let its_job = running_turns().get(&key).and_then(|turns| {
        let own = turns.iter().find(|t| t.turn.shares_mailbox(turn))?;
        own.heeds.clone()
    });
    if let Some((read, stopping)) = its_job {
        let read = Arc::new(AtomicU64::new(read.load(Ordering::SeqCst)));
        heeds(arc, id, (read, stopping), cancel);
    }
}

fn heeds(arc: &ArcStore, id: &str, (read, stopping): Heeds, cancel: &CancelToken) {
    if !is_job(id) {
        return;
    }
    let (arc, id) = (arc.clone(), id.to_owned());
    cancel.before_changes(move || {
        if stopping.is_cancelled() {
            return BeforeChange::Stop;
        }
        let (Some(job), Ok(Some(task))) = (of(&arc, &id), arc.get_scheduled_task(&id)) else {
            return BeforeChange::Go;
        };
        // Before what it was told, which the chat's turn saves before it is over.
        let since = task.body.created_at_ms.unwrap_or(0);
        let unfinished = arc.has_unfinished_message(&job.asker, since);
        let (Some(job), Ok(Some(task))) = (of(&arc, &id), arc.get_scheduled_task(&id)) else {
            return BeforeChange::Go;
        };
        if told(&job, &task.body) != read.load(Ordering::SeqCst) {
            return BeforeChange::Reread;
        }
        // A journal that can't be read now may hold the word that stops this.
        if unfinished.unwrap_or(true) || job.held.is_some() {
            BeforeChange::Wait
        } else {
            BeforeChange::Go
        }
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
                news.push(format!(
                    "{NEWS_PREFIX} the conversation this job came from tells you {mark}:\n{}",
                    said.text
                ));
            }
        }
    }
    for (id, job) in asked_here(arc, session, trust) {
        let head = job.hold_head(&id);
        let tells = job.holds != job.holds_told && job.ended.is_none();
        if tells && answered(history, &head).is_none() {
            news.push(format!("{head}\n{}", job.hold_body(&id)));
        }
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
    for (id, job) in asked_here(arc, session, trust) {
        let hold = job.holds;
        if hold != job.holds_told && answered(history, &job.hold_head(&id)) == Some(true) {
            let _ = update(arc, &id, |job, _| {
                job.holds_told = hold;
                Ok(())
            });
        }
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

    const JOB: &str = "scheduled:handoff-job";
    const ID: &str = "handoff-job";

    /// A job that the chat `chat` handed off, on record as `job`.
    fn handed_off(dir: &std::path::Path) -> ArcStore {
        let arc = ArcStore::open_bundle(dir).unwrap();
        let task = arc.wake_task(ID.into(), "Job".into(), "Work".into(), "family", 1);
        let task = serde_json::to_value(task).unwrap();
        arc.put_record(KIND_SCHEDULED_TASKS, ID, &task).unwrap();
        let job = HandOff {
            asker: "chat".into(),
            job: "Work".into(),
            ..HandOff::default()
        };
        let job = serde_json::to_value(job).unwrap();
        arc.put_record(KIND_HAND_OFFS, ID, &job).unwrap();
        arc
    }

    fn works<'a>(
        arc: &'a ArcStore,
        redactor: &'a SecretRedactor,
        turn: &CancelToken,
    ) -> InTurn<'a> {
        let running = InTurn::begin(arc, redactor, JOB, turn, Trust::Family, None, false);
        running.heeds_its_chat(turn, &CancelToken::new());
        running
    }

    fn writes(arc: &ArcStore, word: WaitWord, seq: u64) -> usize {
        let chat = ("chat", Trust::Family);
        heard_word(arc, chat, None, (word, "their words", seq), 2)
    }

    #[test]
    fn the_newest_word_counts_whichever_is_heard_first() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
        let _running = works(&arc, &redactor, &turn);
        let still = || {
            let on_record = of(&arc, ID).unwrap().held.is_some();
            assert_eq!(turn.is_paused(), on_record);
            on_record
        };
        assert_eq!(writes(&arc, WaitWord::GoOn, 2), 0);
        assert_eq!(writes(&arc, WaitWord::Wait, 1), 0);
        assert!(!still(), "the older wait won");
        let stood = turn.paused_for();
        assert_eq!(
            stood,
            Duration::ZERO,
            "the older wait froze it for a moment"
        );
        assert_eq!(writes(&arc, WaitWord::Wait, 4), 1);
        assert_eq!(writes(&arc, WaitWord::GoOn, 3), 0);
        assert!(still(), "the older go on won");
    }

    #[test]
    fn an_older_wait_ends_no_command_of_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
        let chat = InTurn::begin(&arc, &redactor, "chat", &turn, Trust::Family, None, false);
        chat.heeds_its_chat(&turn, &CancelToken::new());
        writes(&arc, WaitWord::GoOn, 2);
        writes(&arc, WaitWord::Wait, 1);
        assert_eq!(turn.command_stops(), 0);
        writes(&arc, WaitWord::Wait, 3);
        assert_eq!(turn.command_stops(), 1);
    }

    #[test]
    fn a_yes_ends_only_the_wait_that_came_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        assert_eq!(writes(&arc, WaitWord::Wait, 1), 1);
        heard_yes(&arc, JOB, 2, 2);
        assert_eq!(hold_of(&arc, JOB), None);
        assert_eq!(writes(&arc, WaitWord::Wait, 4), 1);
        heard_yes(&arc, JOB, 3, 2);
        let hold = hold_of(&arc, JOB).expect("the older yes won");
        // One given elsewhere is taken up, and has to wait for its turn.
        assert_eq!(writes(&arc, WaitWord::GoOn, 5), 1);
        assert_eq!(writes(&arc, WaitWord::Wait, 6), 1);
        may_go_on(&arc, JOB, hold);
        let hold = hold_of(&arc, JOB).expect("a yes from before the wait won");
        // It stands still already, and they say it again.
        assert_eq!(writes(&arc, WaitWord::Wait, 7), 0);
        may_go_on(&arc, JOB, hold);
        let hold = hold_of(&arc, JOB).expect("a yes from before the second wait won");
        may_go_on(&arc, JOB, hold);
        assert_eq!(hold_of(&arc, JOB), None);
    }

    #[test]
    fn an_older_word_changes_nothing_while_the_record_cant_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
        let _running = works(&arc, &redactor, &turn);
        let hears = |word, seq| job_heard(&arc, ID, (word, "their words", seq), 2);
        assert!(hears(WaitWord::Wait, 1));
        heard_yes(&arc, JOB, 4, 2);
        let stood = turn.paused_for();
        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
        db.execute_batch("ALTER TABLE arc_records RENAME TO away")
            .unwrap();
        assert!(!hears(WaitWord::Wait, 3));
        assert_eq!(turn.paused_for(), stood, "the older wait froze it");
        assert!(hears(WaitWord::Wait, 5));
        assert!(turn.is_paused(), "a wait that can't be saved still counts");
    }

    #[test]
    fn an_older_yes_ends_no_wait_that_couldnt_be_saved() {
        for in_chat in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let arc = handed_off(dir.path());
            let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
            let _running = works(&arc, &redactor, &turn);
            assert_eq!(writes(&arc, WaitWord::Wait, 1), 1);
            let hold = hold_of(&arc, JOB).unwrap();
            let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
            db.execute_batch(
                "CREATE TRIGGER no_room BEFORE UPDATE ON arc_records
                 BEGIN SELECT RAISE(ABORT, 'no room'); END",
            )
            .unwrap();
            writes(&arc, WaitWord::Wait, 3);
            assert_eq!(of(&arc, ID).unwrap().waits, 1, "it could be saved");
            db.execute_batch("DROP TRIGGER no_room").unwrap();
            match in_chat {
                true => heard_yes(&arc, JOB, 2, 2),
                false => may_go_on(&arc, JOB, hold),
            }
            assert!(turn.is_paused(), "the older yes won, in_chat: {in_chat}");
            assert_eq!(writes(&arc, WaitWord::GoOn, 4), 1);
            assert!(!turn.is_paused());
        }
    }

    #[test]
    fn a_word_that_couldnt_be_saved_is_saved_later() {
        for last in ["wait", "go on", "yes"] {
            let dir = tempfile::tempdir().unwrap();
            let arc = handed_off(dir.path());
            let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
            // A wait has to be saved with no turn running too.
            let running = (last != "wait").then(|| works(&arc, &redactor, &turn));
            let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
            db.execute_batch(
                "CREATE TRIGGER no_room BEFORE UPDATE ON arc_records
                 BEGIN SELECT RAISE(ABORT, 'no room'); END",
            )
            .unwrap();
            assert_eq!(writes(&arc, WaitWord::Wait, 1), 1);
            match last {
                "go on" => assert_eq!(writes(&arc, WaitWord::GoOn, 2), 1),
                "yes" => heard_yes(&arc, JOB, 2, 2),
                _ => {}
            }
            assert!(!turn.is_paused(), "it stands still after {last}");
            // Long enough for it to be tried again, and fail again.
            std::thread::sleep(Duration::from_millis(1500));
            assert_eq!(of(&arc, ID).unwrap().held_seq, 0, "it could be saved");
            db.execute_batch("DROP TRIGGER no_room").unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while of(&arc, ID).unwrap().held_seq == 0 {
                let late = std::time::Instant::now() > until;
                assert!(!late, "nobody saved {last}");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(of(&arc, ID).unwrap().held.is_some(), last == "wait");
            assert!(!turn.is_paused(), "it stands still after {last}");
            drop(running);
        }
    }

    #[test]
    fn a_yes_for_a_job_without_a_record_is_not_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        heard_yes(&arc, JOB, 1, 2);
        let words = one_word_at_a_time();
        let newest = words.get(&turn_key(&arc, JOB)).unwrap();
        assert!(newest.unsaved.is_none() && !newest.looks);
    }

    #[test]
    fn a_sub_agent_stands_still_with_the_turn_that_started_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let redactor = SecretRedactor::new();
        let (parent, newer, child) = (CancelToken::new(), CancelToken::new(), CancelToken::new());
        let _parent = works(&arc, &redactor, &parent);
        let another = works(&arc, &redactor, &newer);
        sub_agent_heeds(&arc, JOB, &parent, &child);
        let turns = pauses_of(&arc, JOB);
        turns[1].pause();
        assert!(newer.is_paused() && !child.is_paused());
        turns[1].carry_on();
        turns[0].pause();
        assert!(parent.is_paused() && child.is_paused());
        turns[0].carry_on();
        drop(turns);
        drop(another);
        assert_eq!(writes(&arc, WaitWord::Wait, 1), 1);
        assert!(parent.is_paused());
        assert!(child.is_paused(), "it heeds the turn that ended");
    }

    #[test]
    fn a_sub_agent_that_outlives_its_turn_still_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let redactor = SecretRedactor::new();
        let (parent, child) = (CancelToken::new(), CancelToken::new());
        let running = works(&arc, &redactor, &parent);
        sub_agent_heeds(&arc, JOB, &parent, &child);
        assert_eq!(writes(&arc, WaitWord::Wait, 1), 1);
        drop(running);
        drop(parent);
        let _another = works(&arc, &redactor, &CancelToken::new());
        assert!(child.is_paused());
        assert_eq!(writes(&arc, WaitWord::GoOn, 2), 1);
        assert!(!child.is_paused(), "it stands still for good");
    }

    #[test]
    fn a_turn_that_begins_while_a_word_is_saved_does_not_undo_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let redactor = SecretRedactor::new();
        let first = CancelToken::new();
        let _first = works(&arc, &redactor, &first);
        std::thread::scope(|scope| {
            // As `heard_word` does it: stand still first, then save.
            let word = one_word_at_a_time();
            pauses_of(&arc, JOB)[0].pause();
            scope.spawn(|| drop(works(&arc, &redactor, &CancelToken::new())));
            // Listed, so what it does next is look at the record.
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while pauses_of(&arc, JOB).len() < 2 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let began = pauses_of(&arc, JOB).len() == 2;
            std::thread::sleep(Duration::from_millis(300));
            let undone = !first.is_paused();
            update(&arc, ID, |job, _| {
                job.held = Some("wait".into());
                Ok(())
            })
            .unwrap();
            drop(word);
            assert!(began, "the other turn never began");
            assert!(!undone, "it went on before the word was saved");
        });
        assert!(first.is_paused());
    }

    #[test]
    fn a_job_goes_on_once_its_record_can_be_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let arc = handed_off(dir.path());
        let (redactor, turn) = (SecretRedactor::new(), CancelToken::new());
        let _running = works(&arc, &redactor, &turn);
        // It stands still, and the word to go on is on record.
        pauses_of(&arc, JOB)[0].pause();
        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
        db.execute_batch("ALTER TABLE arc_records RENAME TO away")
            .unwrap();
        keep_pace(&arc, ID);
        assert!(turn.is_paused(), "its record could be read");
        db.execute_batch("ALTER TABLE away RENAME TO arc_records")
            .unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while turn.is_paused() {
            assert!(std::time::Instant::now() < until, "nobody looked again");
            std::thread::sleep(Duration::from_millis(50));
        }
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
        wake(&arc, &mut row, 2, &mut scan).unwrap();
        assert!(scan.fired.is_empty());
        assert!(
            newer
                .news(&[])
                .iter()
                .any(|text| text.contains("Which one?"))
        );
        drop(newer);
        wake(&arc, &mut row, 3, &mut scan).unwrap();
        assert_eq!(scan.fired, ["wake-job-1"]);
        let wake = arc.get_scheduled_task("wake-job-1").unwrap().unwrap();
        assert!(wake.body.prompt.contains("Which one?"));
    }
}
