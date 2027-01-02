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
//! When one that carries a person's words finishes, someone who knows only those words uses what it
//! made before the chat hears ([`fresh_look`]).
//! A reminder whose own turn is refused or keeps failing is left to the board ([`wake_lost`]). One
//! that restarts cut off wakes the agent first, and is left to the board only if that tells nobody.
//!
//! A job can go to a coding tool instead ([`crate::heart::coding_tools`]). Its task then has no
//! turns: it stays `watching` while the tool works, and what the tool's `status` prints takes the
//! place of a history.

use crate::heart::asks::{self, WaitsFor};
use crate::heart::cards::is_card;
use crate::heart::coding_tools::{
    Do, Failed, Held, Run, State, Status, Tools, busy_until, hold, is_held,
};
use crate::heart::fresh_look;
use crate::heart::looks;
use crate::heart::monitors::{self, Scan, turn_key};
use crate::heart::scheduler::resolve_task_trust;
use crate::proprioception::card_words::CardDesks;
use ouro_arc::{
    ArcStore, HabitOrigin, KIND_HAND_OFFS, KIND_SCHEDULED_TASKS, Record, ScheduledTask,
    TASK_PAUSED, TASK_WATCHING, format_iso8601_utc,
};
use ouro_core::exec::{Answering, UnderWay};
use ouro_core::redact::SecretRedactor;
use ouro_core::turn::{TurnError, TurnOutcome};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, OsRng, Pause, Role, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, TriedModel, Trust, deed, random_hex, telling_arg,
};
use ouro_hands::CompositeTools;
use ouro_hands::alarms::brief;
use ouro_mind::bundle::desk_roots;
use ouro_mind::now::{NEWS_PREFIX, gist};
use ouro_sense_host::control::{WaitWord, wait_word};
use ouro_sense_host::host::{Ask, Host};
use ouro_sense_host::relay::About;
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::InboundParams;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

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
    /// What they wrote or agreed to since, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    words_since: Vec<String>,
    /// The plan it belongs to and which part, or where one was looked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    part_of: Option<String>,
    /// What they asked and the card it goes on once this is over. `None` without a card, and for a guest.
    #[serde(skip_serializing_if = "Option::is_none")]
    on_card: Option<OnCard>,
    /// Who asked for it and where, for a habit it makes. `None` when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<HabitOrigin>,
    /// Whose message it was handed off for. `None` when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    wanted: Option<Wanted>,
    /// When the turn that handed it off read the chat. What the chat was told after that, the job
    /// may not know.
    since_ms: u64,
    /// How it ended last says what it did: it finished.
    finished: bool,
    /// How the news of its last end begins in the asker's history, once it is there.
    #[serde(skip_serializing_if = "Option::is_none")]
    told_as: Option<String>,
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
    /// The first look at what its last stretch of work made.
    #[serde(skip_serializing_if = "Option::is_none")]
    look: Option<FirstLook>,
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
    /// The turn whose `say` was last refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<Refused>,
    /// What they wrote that has it stand still where it is, until it may go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) held: Option<String>,
    /// A model judged that [`Self::held`] may mean wait: they didn't say just that.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    held_by_guess: bool,
    /// How often they had it stand still or go on, and up to where its chat has been told.
    holds: u32,
    holds_told: u32,
    /// How often they said to wait, also while it stood still already.
    waits: u32,
    /// The place in the journal of the newest message that said to wait or to go on.
    held_seq: u64,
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

/// Who wanted a job done, as [`Answering`] tells it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Wanted {
    /// Who in a group wrote the message, empty when that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    writers: Vec<String>,
}

impl Wanted {
    fn of(message: &Answering) -> Self {
        Self {
            by: message.asker().map(Into::into),
            writers: message.askers().to_vec(),
        }
    }

    /// `other` asks for something in the same job, so what it does may be for any of them.
    fn join(&mut self, other: &Self) {
        if self != other {
            self.by = Some(String::new());
            self.writers.clear();
        }
    }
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

/// What a person asked, for the `## Asked for` of the card a job is part of. Desk takes up first
/// what somebody asked for, and knows it only by the open items there. It starts a worker on those,
/// so they go there once the job has ended and nobody has it go on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OnCard {
    cards: String,
    /// What they wrote, each on one line, and when, oldest first.
    asked: Vec<(u64, String)>,
}

impl OnCard {
    fn add(&mut self, words: &str, at_ms: u64) {
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        self.asked.push((at_ms, words));
    }

    /// How to put it there. Whether words ask for anything takes a reader, so that is left to
    /// whoever reads this. With `refused`, the job whose request a model refused, it names that job
    /// instead of their words.
    fn how(&self, refused: Option<&str>) -> String {
        let line = |at_ms: u64, what: &str, parts: &str| {
            let at = format_iso8601_utc(at_ms);
            let (day, time) = (&at[..10], &at[11..16]);
            format!("- **{day} {time} UTC, <their name>:** {what}\n  - [ ] {parts}\n")
        };
        let lines: String = match (refused, self.asked.first()) {
            (Some(id), Some((at_ms, _))) => {
                let what = format!("what they asked in job `{id}`");
                line(*at_ms, &what, "what is left of it")
            }
            _ => {
                let asked = self.asked.iter();
                let each = "<each thing they asked for, on a line of its own>";
                asked
                    .map(|(at_ms, words)| line(*at_ms, &format!("\"{words}\""), each))
                    .collect()
            }
        };
        format!(
            "\nOnce you have told them, and unless this job goes on or you hand the rest off: what \
             they asked has to stand on the card this is part of ({}), or whatever is left of it \
             waits as if nobody asked. Read that card's `## Asked for`. Each ask below that asks \
             for something and isn't there yet goes at the end of that section, or in a new one if \
             there is none, with `task_update` and its `replace_section`. That replaces the whole \
             section, so give it all that stands there too, without the heading. Then read the \
             card again to see that it is there.\n\
             {lines}\
             Write `- [x]` for what is done, and tick what stands there already once it is. If \
             something is left, say what in the card's next step, and if the card is done or \
             archived, bring it back to `processing`: Desk then starts a worker on it. Words that \
             only talk something over, answer a question or ask how it stands add nothing.",
            self.cards
        )
    }
}

/// A look at finished work by someone who knows only what was asked ([`fresh_look`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FirstLook {
    /// The task that looks, if there was something to open.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    started_ms: u64,
    /// What the chat is told of it; `None` while it goes on.
    #[serde(skip_serializing_if = "Option::is_none")]
    said: Option<String>,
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

    /// `text` as a turn of `chat` reads it: its links are for the chat that asked for the job.
    fn for_chat(&mut self, chat: &str, text: String) -> String {
        if self.asker == chat {
            return text;
        }
        self.keep_hidden(&text);
        without_keys(&text)
    }

    /// The news has reached the asker, or is on its way in a reminder of its own. In the asker's
    /// history it begins `so`, if it is put there.
    fn told(&mut self, so: Option<String>) {
        if self.news.take().is_some_and(|n| n.kind == Kind::Ended) {
            self.done = true;
            self.ended = None;
            self.told_as = so;
            if let Some(tool) = &mut self.tool {
                tool.unheard = None;
            }
        }
    }

    /// `message` of a turn that works on it as `id`, as one for the chat and whoever asked there.
    fn acting(&self, id: &str, message: Answering) -> Answering {
        let wanted = self.wanted.as_ref();
        // Not known, it may be any of them.
        let by = wanted.map_or_else(|| Some(String::new()), |wanted| wanted.by.clone());
        message
            .sent_by(by)
            .written_by(wanted.map_or(&[][..], |wanted| &wanted.writers))
            .for_job(id, &self.asker)
            .knowing(self.since_ms)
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
        if self.held_by_guess {
            return format!(
                "They wrote: {words}\nA quick look took that to mean it should wait, so it starts \
                 nothing more until you decide, and what it has done is kept. {command} still ends \
                 by itself.\nThe job: {job}\nIf they didn't mean this job, or it is still wanted \
                 as it is, let it go on now from where it is with `hand_off` {}, and don't \
                 mention that it waited. If something about it is to change, `say` that instead: \
                 that ends its frozen command, and it reads it before it goes on. If they no \
                 longer want it, end it with `cancel_scheduled_task`. Otherwise tell them in a few \
                 words that it waits, and ask what they want.",
                json!({"id": id, "say": "go on"})
            );
        }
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
                 ask them. Pass it on with `hand_off` {}, and what they wrote in `words` too.",
                json!({"id": id, "say": "<the answer, in their words>"})
            ),
            Kind::Waits => {
                "Tell them it needs their yes: `ouro-v2 approvals` on this machine lists what \
                 it asks for, and how to approve or deny it. It goes on by itself with the answer, \
                 and you are woken with how it ends."
                    .into()
            }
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
        // Another try may still do it, so the news of the last one has this.
        if kind == Kind::Ended
            && !news.is_some_and(|n| n.one_waits)
            && let Some(theirs) = self.on_card.as_ref().filter(|on| !on.asked.is_empty())
        {
            body.push_str(&theirs.how(refused.then_some(id)));
        }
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

/// Who is woken when `task` is due, as the turn that sets it reads it: [`woke`] and the scheduler
/// go by the same [`owner`].
pub(crate) fn wakes(arc: &ArcStore, task: &ScheduledTask) -> String {
    let own_turn = format!("a turn of its own, in session `scheduled:{}`", task.id);
    match (
        owner(arc, task),
        &task.target_sense,
        &task.target_conversation_id,
    ) {
        (Err(error), ..) => format!(
            "unknown: the scheduled task was saved, but its wake recipient could not be looked \
             up: {error}. Check `list_scheduled_tasks` before counting this as separate work."
        ),
        (Ok(Some((id, _))), ..) => format!(
            "this handed-off job (`{id}`), which goes on with the prompt as a message. It starts \
             no separate work, and this job normally isn't over until then. If this job has \
             ended by then, it is {own_turn}. If this job was cancelled, nobody is woken."
        ),
        (_, Some(sense), Some(chat)) => {
            format!("{own_turn}, not this one. It reports to `{chat}` on `{sense}`.")
        }
        _ => format!(
            "{own_turn}, not this one. Its reply reaches nobody, so the prompt has to say whom to \
             `send_message`, if anyone."
        ),
    }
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

/// Whether task `id` is a handed-off job, the first look at what one made, the wake that tells of
/// one, or what tells of a wake that was lost.
///
/// The id says so, because another machine has the wake without the record of its job.
pub(crate) fn is_of_one(id: &str) -> bool {
    let id = id.strip_prefix(super::scheduler::LOST).unwrap_or(id);
    let id = id.strip_prefix(super::scheduler::REFUSED).unwrap_or(id);
    fresh_look::is_look(id) || id.strip_prefix("wake-").unwrap_or(id).starts_with(PREFIX)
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
/// handed-off job, which only this machine tells the asker of, the first look at what one made here,
/// or the review of a request for Family, which only this machine has.
pub(crate) fn keeps_record(arc: &ArcStore, id: &str) -> bool {
    fresh_look::is_look(id)
        || monitors::of(arc, id).is_some()
        || of(arc, id).is_some()
        || arc.reviews_family_request(id)
}

/// `message`, answered in `session`, as the turn there acts on it: a job for the chat that handed it
/// off, as does the wake that tells of one. Both may have missed what that chat was told since.
pub(crate) fn acting(arc: &ArcStore, session: &str, message: Answering) -> Answering {
    let Some(id) = job_in(session) else {
        return message;
    };
    match of(arc, of_wake(id).unwrap_or(id)) {
        Some(job) => job.acting(id, message),
        None => message,
    }
}

/// The job that the wake `id` tells of.
pub(crate) fn of_wake(id: &str) -> Option<&str> {
    job_of_wake(id).map(|(_, job)| job)
}

/// Whether the chat whose `history` this is has been told that job `id` finished. What a wake did
/// itself, its chat never hears.
pub(crate) fn chat_heard(arc: &ArcStore, id: &str, history: &[Message]) -> bool {
    let told_as = || {
        let job = of(arc, id).filter(|job| job.finished)?;
        match &job.told_with {
            // Its news since then doesn't say how this one ended.
            Some((with, n)) => of(arc, with).filter(|with| with.news_n == *n)?.told_as,
            None => job.told_as,
        }
    };
    told_as().is_some_and(|so| {
        let shows = |text: &str| text.contains(&so) && text.contains(id);
        answered_since(history, shows) == Some(true)
    })
}

/// The tools that make a job, from a turn that would give a habit it makes `origin` and read its
/// chat at `since_ms`. A handed-off job keeps that and who `wanted` it, and every job keeps
/// `friend`, who asked for it, by id.
struct Asked {
    origin: Option<HabitOrigin>,
    friend: Option<String>,
    wanted: Option<Wanted>,
    since_ms: u64,
    opening: Option<Opening>,
    also: Vec<String>,
    store: Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
}

/// The request and, after an approval, the separate turn key that later corrections join.
pub(crate) struct Opening {
    pub to: Option<ReplyTo>,
    pub key: String,
    pub continued: Option<String>,
}

/// `tools`, with the jobs made through them keeping who asked and where.
pub(crate) fn asked_by(
    origin: Option<HabitOrigin>,
    friend: Option<String>,
    message: Option<&Answering>,
    opening: Option<Opening>,
    store: &Arc<ArcStore>,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    if origin.is_none() && message.is_none() && opening.is_none() {
        return tools;
    }
    let asked = Asked {
        friend: friend.filter(|_| origin.is_some()),
        origin,
        wanted: message.map(Wanted::of),
        since_ms: message.map_or(0, Answering::knows_ms),
        opening,
        also: message.map_or_else(Vec::new, |m| m.also().to_vec()),
        store: Arc::clone(store),
        tools: Arc::clone(&tools),
    };
    Arc::new(CompositeTools::new(vec![Arc::new(asked), tools]))
}

#[derive(Debug, Default)]
struct Request {
    words: Option<String>,
    to: Option<Value>,
    dated: Vec<(u64, String)>,
}

impl Asked {
    /// Keep the request's constraints even when the job summary leaves them out.
    fn addressed(&self, call: &ToolCall) -> Result<Option<(ToolCall, Request)>, String> {
        let Some(opening) = &self.opening else {
            return Ok(None);
        };
        if call.name != "hand_off" || text(&call.input, "job").is_none() {
            return Ok(None);
        }
        let mut call = call.clone();
        let named = !call.input["answer_to"].is_null();
        let supplied = text(&call.input, "words");
        if named && supplied.is_some() {
            return Ok(None);
        }
        let mut request = request_words(
            &self.store,
            &opening.key,
            &self.also,
            opening.continued.as_deref(),
            named,
        )?;
        if supplied.is_some() && supplied != request.words.as_deref() {
            request.dated.clear();
        } else if let Some(words) = request.words.take() {
            call.input["words"] = json!(words);
        }
        if !named
            && let Some(to) = request
                .to
                .take()
                .or_else(|| opening.to.as_ref().map(ReplyTo::arguments))
        {
            call.input["answer_to"] = to;
        }
        Ok(Some((call, request)))
    }
}

/// Never give the worker a quote, delivery notice or approval status as the person's words.
fn request_words(
    store: &ArcStore,
    key: &str,
    also: &[String],
    continued: Option<&str>,
    named: bool,
) -> Result<Request, String> {
    let inbound = |key: &str| crate::chat_detail::inbound(store, key).map_err(|e| e.to_string());
    let Some((sense, first)) = inbound(key)? else {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1 AND json_type(payload, '$.params') IS NULL";
        let direct = store.find_payload(sql, &[key]).map_err(|e| e.to_string())?;
        return Ok(Request {
            words: direct.and_then(|p| text(&p, "message").map(str::to_owned)),
            ..Request::default()
        });
    };
    let native_topic = |p: &InboundParams| {
        p.thread_id.is_some()
            && !ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&p.transport.as_str())
    };
    let thread = |p: &InboundParams| {
        if native_topic(p) {
            return p.thread_id.clone();
        }
        ouro_sense_host::host::reply_target(p)
    };
    let mut messages = BTreeMap::new();
    let sequence = |key: &str| store.inbound_sequence(key).map_err(|e| e.to_string());
    let mut joined =
        ouro_sense_host::host::reviewed_keys(store, &first).map_err(|e| e.to_string())?;
    joined.extend(store.joined_to(key).map_err(|e| e.to_string())?);
    joined.extend_from_slice(also);
    if let Some(current) = continued.filter(|c| *c != key) {
        joined.extend(store.joined_to(current).map_err(|e| e.to_string())?);
    }
    let mut joined_to = None;
    let mut first_thread = thread(&first);
    let chat = first.conversation_id.clone();
    if !ouro_sense_host::relay::is_relay(&first.transport_meta) {
        messages.insert(sequence(key)?, first);
    }
    for other in joined {
        let Some((from, next)) = inbound(&other)? else {
            continue;
        };
        if from != sense
            || next.conversation_id != chat
            || ouro_sense_host::relay::is_relay(&next.transport_meta)
        {
            continue;
        }
        if messages.is_empty() {
            // News or a second look opened the turn. Follow the first actual request.
            first_thread = thread(&next);
            // A topic with its own session is already addressed by the host's thread_id.
            if !native_topic(&next) {
                let mut to = json!({"sense": sense, "conversation_id":chat});
                if let Some(parent) = &first_thread {
                    to["in_reply_to"] = json!(
                        ouro_sense_host::host::message_id(&next)
                            .as_ref()
                            .unwrap_or(parent)
                    );
                }
                joined_to = Some(to);
            }
        } else if first_thread != thread(&next) {
            return Err(if named {
                "Several threads are open. Give `words` from the request you're handing off."
            } else {
                "Several threads are open. Give `words` and the `answer_to` shown with the request you're handing off."
            }.into());
        }
        messages.insert(sequence(&other)?, next);
    }
    let mut dated = Vec::new();
    for p in messages.into_values() {
        let words = p
            .content_blocks
            .into_iter()
            .filter_map(|block| match block {
                ouro_sense_sdk::ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !words.trim().is_empty() {
            dated.push((p.sent_at, words));
        }
    }
    Ok(Request {
        words: (!dated.is_empty()).then(|| {
            dated
                .iter()
                .map(|(_, s)| s.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }),
        to: joined_to,
        dated,
    })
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
        // Before the job can read what it is told.
        if let ("hand_off", Some(id), Some(_), Some(by)) = (
            &*call.name,
            text(&call.input, "id"),
            text(&call.input, "say"),
            &self.wanted,
        ) {
            let chat = ouro_hands::chat_of(Some(&self.store), ctx);
            let _ = update(&self.store, id, |job, _| {
                if let Some(wanted) = &mut job.wanted
                    && (job.asker == chat || !ctx.trust.is_guest())
                {
                    wanted.join(by);
                }
                Ok(())
            });
        }
        let addressed = match self.addressed(call) {
            Ok(call) => call,
            Err(error) => return ToolOutcome::error(error),
        };
        let call = addressed.as_ref().map_or(call, |(call, _)| call);
        let done = self.tools.execute_cancellable(call, ctx, cancel);
        // A command that isn't watched makes no job, whatever it prints.
        if call.name == "shell" && call.input["wake_on"].as_str().is_none_or(str::is_empty) {
            return done;
        }
        let made: Value = serde_json::from_str(&done.content).unwrap_or_default();
        let handed_off = made["handed_off"].as_array().into_iter().flatten();
        for id in handed_off.clone().filter_map(Value::as_str) {
            // The job runs without them too: only who asked would be missing.
            let _ = update(&self.store, id, |job, _| {
                job.origin.clone_from(&self.origin);
                job.wanted.clone_from(&self.wanted);
                job.since_ms = self.since_ms;
                if let (Some(card), Some((_, request))) = (&mut job.on_card, &addressed)
                    && !request.dated.is_empty()
                    && let Some((fallback, _)) = card.asked.first().cloned()
                {
                    card.asked.remove(0);
                    for (sent, words) in &request.dated {
                        card.add(words, if *sent == 0 { fallback } else { *sent });
                    }
                }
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
pub(crate) fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn call(
    store: &ArcStore,
    host: Option<&Host>,
    bundle_root: Option<&Path>,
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
        (true, false, false) => start(
            store,
            host,
            bundle_root,
            redactor,
            now_ms,
            input,
            ctx,
            tools,
            cancel,
        ),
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

#[allow(clippy::too_many_arguments)]
fn start(
    store: &ArcStore,
    host: Option<&Host>,
    bundle_root: Option<&Path>,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
    tools: Option<&Tools>,
    cancel: &CancelToken,
) -> Result<Value, String> {
    if of_job(store, &ctx.session_id) {
        return Err(
            "nothing was started: you are in a job that was handed off, and a job can't hand off \
             another. Use a sub-agent for a part of this job. List separate work in your result as \
             not started, for the conversation this job came from to hand off. A one-time \
             `schedule_task` with no target chat is no way round this: it only wakes this job"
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
    // An attachment-only chat message (for instance a voice note) has no verbatim text.
    let chat = ctx
        .session_id
        .split_once(':')
        .is_some_and(|(sense, _)| crate::HANDS_OFF_IN.contains(&sense));
    if answer_to.is_some() && words.is_none() && !chat {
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
    let asked = host.and_then(|host| who_asked(host, &asker, answer_to.as_ref(), ctx.trust));
    let desk = bundle_root.filter(|root| desk_roots(root).iter().any(|(_, desk)| desk.is_dir()));
    let live_cards = |root: &Path, text: &str| {
        let named = CardDesks::read(root).named(text, []);
        let live = named.into_iter().filter(|id| is_card(root, id));
        live.map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let plan = part_of.unwrap_or_default();
    let cards = desk.map(|root| live_cards(root, &format!("{plan}\n{job}")));
    // The brief may name other cards too, and the ask is on this one.
    let its_card = desk.map(|root| live_cards(root, plan));
    // A guest's job has no desk to put them on.
    let theirs = its_card
        .filter(|cards| !cards.is_empty() && !ctx.trust.is_guest())
        .map(|cards| {
            let sent_ms = asked.as_ref().map(|(_, message)| message.sent_at);
            let mut theirs = OnCard {
                cards,
                asked: Vec::new(),
            };
            if let Some(words) = words {
                theirs.add(words, sent_ms.filter(|at| *at > 0).unwrap_or(now_ms));
            }
            theirs
        });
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
             done.\n\nThe job:\n{job}\nDone means: {done_when}\n"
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
        let wait = match &tool {
            None => {
                "To wait for something such as CI, don't sit in a call: run `shell` with \
                     `wake_on`, or `schedule_task` once with no chat to send to, and end your turn; \
                     that starts you again here and nobody else. Your result goes back only when none of those \
                     is left. "
            }
            Some(_) => "",
        };
        prompt.push_str(&format!(
            "\nYour final text goes back to that conversation, which tells the person, so don't \
             write to them yourself. Make it the whole result. {let_down} When you can't go on \
             without an answer, {ask}. {wait}You can't hand work off from this job, so list separate \
             work in your result as not started, for that conversation to hand off. \
             If you have to stop early, end with why, what is done and \
             which parts are left."
        ));
        if words.is_some() {
            prompt.push_str(&format!("\n\n{}", fresh_look::NAME_IT));
        }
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
            on_card: theirs.clone(),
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
    let source = store.tool_source(ctx, now_ms);
    let saved = store.transaction(|tx| {
        for (id, task, record) in &rows {
            tx.put_record_from(KIND_SCHEDULED_TASKS, id, task, &source)?;
            tx.put_record_from(KIND_HAND_OFFS, id, record, &source)?;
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
    let back = match (&asked, &answer_to) {
        (Some(_), _) => "by a message in the chat that asked",
        (None, Some(_)) => "to be told to the person where they asked",
        (None, None) => "in a turn of your own, since `answer_to` names no chat",
    };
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
    let mut done = json!({
        "handed_off": ids,
        "next": format!(
            "It works on its own now. You are woken once each when it ends, asks something or goes \
             quiet, {back}, so don't wait for it or look in on it. Tell the person you're on it, if you haven't.{placed}"
        ),
    });
    if !not_started.is_empty() {
        done["not_started"] = json!(not_started);
    }
    Ok(done)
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
    if let Some(named) = named {
        if named != (&sense, &asked.conversation_id) {
            return None;
        }
        set_thread(&mut asked, field("in_reply_to"));
    }
    Some((sense, asked))
}

pub(crate) fn set_thread(asked: &mut InboundParams, id: Option<&str>) {
    // A relay with no reply metadata otherwise falls back to the old iMessage thread.
    asked.thread_id = None;
    if let Some(id) = id {
        asked.transport_meta["reply_to"] = json!({"message_id": id});
    } else if let Some(meta) = asked.transport_meta.as_object_mut() {
        meta.remove("reply_to");
    }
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

/// A reporting job may mention a backup only to the one-to-one family chat that asked for it.
pub(crate) fn family_report_to(
    store: &ArcStore,
    session: &str,
    trust: Trust,
) -> Option<crate::ReplyTo> {
    if trust != Trust::Family {
        return None;
    }
    let job = of(store, job_in(session)?)?;
    let (sense, asked) = job.asked?;
    if ouro_sense_host::identity::is_group(&asked.transport, &asked.transport_meta) {
        return None;
    }
    let to = job.answer_to?;
    let to = crate::hands::tools::destination(&to).ok()?;
    if to.sense != sense || to.conversation_id != asked.conversation_id {
        return None;
    }
    Some(crate::ReplyTo {
        sense,
        conversation_id: asked.conversation_id,
        message_id: None,
        in_reply_to: to.in_reply_to.map(str::to_owned),
    })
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
    job.ended = Some(Ended {
        stopped,
        text,
        ..Ended::default()
    });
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
    let theirs = text(input, "words");
    let words = match theirs.filter(|theirs| !words.contains(theirs.trim())) {
        Some(theirs) => format!("{words}\nIn their words:\n{theirs}"),
        None => words.into(),
    };
    let elsewhere = store.elsewhere();
    let chat = ouro_hands::chat_of(Some(store), ctx);
    let waits_for = asks::waits_for(store, id, now_ms).unwrap_or_default();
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
    // Its coding tool is told a wait as any other words: no command of its can have it stand still.
    let word = match tool {
        Some(_) => None,
        None => wait_word(&words, ""),
    };
    let mut heard = tool.is_none().then(one_word_at_a_time);
    let was_held = tool.is_none() && stands_still(store, id);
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
        // To one that asked something, or is over, the same words are an answer or more to do.
        let works = job.question.is_none() && job.ended.is_none() && !job.done;
        // Whoever says it here knows it, so its chat needs no word of it.
        job.holds_told = job.holds;
        if works && word == Some(WaitWord::Wait) {
            job.held.get_or_insert_with(|| words.clone());
            job.held_by_guess = false;
            job.waits += 1;
            let next = if cfg!(windows) {
                "It starts nothing more, and what it has done is kept. A command it had begun \
                 still ends by itself. `say` with \"go on\" lets it go on from there."
            } else {
                "It stands still where it is, and what it has done is kept. `say` with \"go on\" \
                 lets it go on from there."
            };
            return Ok(Ok(((next, None), was, (job.clone(), task.clone()))));
        }
        job.held = None;
        job.moved_ms = if was_held { now_ms } else { job.moved_ms };
        if works && was_held && word == Some(WaitWord::GoOn) {
            let next = "It goes on from where it was.";
            return Ok(Ok(((next, None), was, (job.clone(), task.clone()))));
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
        // One that somebody still looks at is no news yet.
        let finished = job.ended.as_ref().filter(|e| e.stopped.is_none());
        let untold = finished.filter(|_| !job.done).map(how_it_ended);
        if let (Some(words), Some(on_card)) =
            (theirs.filter(|_| !ctx.trust.is_guest()), &mut job.on_card)
        {
            on_card.add(words, now_ms);
        }
        job.words_since.extend(theirs.map(Into::into));
        job.wake = None;
        // What comes of it now is told afresh. One that was over goes on to something else than the
        // other tries were at.
        if job.done || job.ended.is_some() {
            job.has_result = false;
            job.beside.clear();
        }
        let mut result = overtaken.and_then(|n| match n.kind {
            Kind::Ended => Some(n.text),
            Kind::Asks if knows => None,
            Kind::Asks => Some(format!(
                "{}\nIf you hadn't read that when you said this, see whether it is answered.",
                n.text
            )),
            Kind::Quiet | Kind::Waits => None,
        });
        result = result.or(untold);
        job.done = false;
        // Nothing has told of what it does from here on.
        job.finished = false;
        (job.told_as, job.told_with) = (None, None);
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
            job.look = None;
            (task.status, task.enabled) = (TASK_WATCHING.into(), true);
        } else {
            job.said_n += 1;
            job.chat_n = job.said_n;
            job.said.push(Said {
                n: job.said_n,
                text: words.clone(),
                tried: false,
                woke: false,
                held: false,
            });
            job.ended = None;
        }
        let result = result.map(|text| job.for_chat(&chat, text));
        Ok(Ok(((next, result), was, (job.clone(), task.clone()))))
    })?;
    let ((next, result), was, set) = told.map_err(|asks| {
        format!("{asks}\nAnswer that with `say`, along with what you wanted to tell it.")
    })?;
    let was_over = was.0.done || was.0.ended.is_some();
    if let Some(mut heard) = heard.take() {
        forget_unsaved(store, id, &mut heard);
        if was_held && word != Some(WaitWord::GoOn) && word != Some(WaitWord::Wait) {
            end_commands(store, id);
        }
        keep_pace_now(store, id, &mut heard);
    }
    if let Some((run, tools)) = tool.as_ref().zip(tools) {
        let mut before = was.0.clone();
        let told = tools.run(id, run, Do::Say(&words), cancel);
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
        if !kept {
            stop_look(store, &mut before).map_err(|e| e.to_string())?;
        }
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
    // The news of its end may have had the chat put a line there already.
    if let Some(on) = set
        .0
        .on_card
        .as_ref()
        .filter(|on| was_over && !on.asked.is_empty())
    {
        told["asked_for"] = json!(format!(
            "If you put an open line for this job under `## Asked for` on {}, take it off while \
             the job goes on, or Desk starts a worker beside it. The news of its end gives you \
             the line again.",
            on.cards
        ));
    }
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
        repeats: false,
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
    (key, refusal, may_have_run): (&str, &Refusal, bool),
    now_ms: u64,
) -> Result<bool, String> {
    let trust = resolve_task_trust(task);
    let to = match answered {
        Some(ask) => Some((&*ask.sense, &*ask.conversation)),
        None => super::scheduler::chat_target(task).filter(|_| !is_of_one(&task.id)),
    };
    let Some((sense, chat)) = to else {
        return Ok(false);
    };
    let to = json!({"sense": sense, "conversation_id": chat});
    let from = format!("scheduled:{}", task.id);
    let Some((sense, asked)) = who_asked(host, &from, Some(&to), trust) else {
        return Ok(false);
    };
    let next = match answered {
        None => super::scheduler::next_run(task),
        Some(_) => None,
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
        None => {
            let what = match task.one_shot {
                true => "A reminder",
                false => "A repeating task",
            };
            let again = next.map_or_else(String::new, |at| {
                format!(
                    " It runs again at {}. If that is refused too, this chat isn't told again.",
                    ouro_arc::format_iso8601_utc(at)
                )
            });
            (
                format!(
                    "{what} of yours that was to write in this chat{set_up} was refused.{again}"
                ),
                "Nothing it wrote here is confirmed as delivered. If they wait for it or would \
                 miss it, tell",
            )
        }
    };
    let also = match next {
        Some(_) => ", when it runs next, that you won't tell them each time it is blocked,",
        None => "",
    };
    let ran = if may_have_run {
        " What you approved may already have run."
    } else {
        ""
    };
    let text = format!(
        "{what} This was so at {}.\n\
         {} Such a refusal can be a mistake.{ran}\n\
         What it was for isn't repeated here, since that may be what was refused. \
         `list_scheduled_tasks` shows it when you give it the id `{}`, if this chat may see it.\n\
         {told} them here, in your own words, that it was blocked{also} and what you do instead. \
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
        repeats: next.is_some(),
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
pub(super) fn is_own_turn(arc: &ArcStore, key: &str, id: &str, began_ms: u64) -> bool {
    asks::original_turn(arc, key)
        .is_ok_and(|original| original.is_some_and(|key| is_run(&key, id, began_ms)))
}

/// Whether the scheduler started the turn with this key for job `id` since `began_ms`.
fn is_run(key: &str, id: &str, began_ms: u64) -> bool {
    let due = key
        .strip_prefix("scheduled:")
        .and_then(|key| key.strip_prefix(id)?.strip_prefix(':')?.parse().ok());
    due.is_some_and(|due: u64| due >= began_ms)
}

/// The last turn of job `id` in `history` since `began_ms`.
fn own_turn<'h>(arc: &ArcStore, history: &'h [Message], id: &str, began_ms: u64) -> &'h [Message] {
    let mut keys = history.iter().filter_map(crate::resume::turn_key);
    let Some(first) = keys.find(|key| is_run(key, id, began_ms)) else {
        return &[];
    };
    let last = keys.rfind(|key| is_own_turn(arc, key, id, began_ms));
    crate::resume::span(history, last.unwrap_or(first))
        .map(|(start, _, end)| &history[start..end])
        .unwrap_or_default()
}

/// Whether this originating turn's job ended, regardless of unrelated turns in its session.
pub(super) fn finished(arc: &ArcStore, id: &str, original: Option<&str>) -> bool {
    let history = saved_history(arc, &format!("scheduled:{id}"));
    of(arc, id).is_some_and(|job| {
        let refused = job.ended.as_ref().is_some_and(|e| e.refused);
        let own = original.is_some_and(|key| is_own_turn(arc, key, id, job.began_ms));
        let turn = own_turn(arc, &history, id, job.began_ms);
        own && (job.done || refused || ouro_core::turn::finished_reply(turn).is_some())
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
            let turn = own_turn(arc, &history, id, job.began_ms);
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

    /// Its work is done and somebody is having a first look at it.
    fn is_looked_at(&self) -> bool {
        self.job.look.as_ref().is_some_and(|l| l.said.is_none())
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

/// Starts the jobs that can go on, and wakes the chats that jobs have news for. `times` are now,
/// when this daemon first scanned, and how long a job may be silent.
pub(crate) fn scan(
    arc: &ArcStore,
    host: Option<&Host>,
    redactor: &SecretRedactor,
    times: (u64, u64, u64),
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    let (now_ms, ..) = times;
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
            awaits_yes: false,
        });
    }
    for row in &mut rows {
        if row.job.done {
            continue;
        }
        if let Err(e) = step(arc, redactor, row, times, scan) {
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
            || tries.iter().any(|i| rows[*i].is_looked_at())
        {
            continue;
        }
        let over = tries.iter().filter(|i| rows[**i].is_over()).count();
        let ended = |row: &Row| {
            if !row.is_over() {
                return "It waits for a yes. You are woken with how it ends.".to_string();
            }
            let Some(ended) = &row.job.ended else {
                return "It was cancelled.".to_string();
            };
            let looked = row.job.look.as_ref().and_then(|l| l.said.as_ref());
            how_it_ended(ended) + &looked.map_or(String::new(), |said| format!("\n\n{said}"))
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
        // Each try may have been told more by itself, and the last of them to be over tells it all.
        let all = || tries.iter().map(|i| &rows[*i]).chain(others());
        let asked = all().filter_map(|r| r.job.on_card.as_ref());
        let mut asked: Vec<_> = asked.flat_map(|on| on.asked.clone()).collect();
        asked.sort();
        let mut seen = HashSet::new();
        asked.retain(|(_, words)| seen.insert(words.clone()));
        // One that ended in the same moment may not have been told of yet.
        let result = |r: &Row| r.job.ended.as_ref().is_some_and(|e| e.stopped.is_none());
        rows[at].job.has_result |= others().any(|r| r.is_over() && result(r));
        if let Some(on_card) = &mut rows[at].job.on_card {
            on_card.asked.clone_from(&asked);
        }
        rows[at].job.tell(Kind::Ended, text);
        if let Some(news) = &mut rows[at].job.news {
            (news.stopped, news.refused) = (stopped, refused);
            news.one_waits = one_waits;
        }
        for row in rows.iter_mut().filter(|r| same_work(r)) {
            row.job.has_result |= !stopped;
            if let Some(on_card) = &mut row.job.on_card {
                on_card.asked.clone_from(&asked);
            }
        }
        let told_with = (rows[at].id.clone(), rows[at].job.news_n);
        for i in tries {
            rows[i].job.group = None;
            if !rows[i].is_over() {
                continue;
            }
            let ended = rows[i].job.ended.clone();
            rows[i].job.finished = ended.as_ref().is_some_and(|e| e.stopped.is_none());
            rows[i].job.told_with = (i != at).then(|| told_with.clone());
            if let Some(ended) = ended.filter(|e| e.stopped.is_some()) {
                rows[i].job.keep_hidden(&ended.text);
            }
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
        return self::scan(arc, host, redactor, times, scan);
    }
    for row in &mut rows {
        if let Err(e) = wake(arc, host, redactor, row, now_ms, scan) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
        }
        if let Some(host) = host
            && let Err(e) = tell_guess(arc, host, redactor, &row.id, now_ms)
        {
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
    the job ran on. A turn below Own trust finds the job only on that machine.)";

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
    times: (u64, u64, u64),
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    let (now_ms, up_since_ms, quiet_after_ms) = times;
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
        stop_look(arc, job)?;
        save_step(arc, row, None)?;
        if was_held {
            let_go_ended(arc, &row.id);
        }
        return Ok(());
    };
    let before = rec.body.clone();
    let task = &mut rec.body;
    if let Some(run) = &job.tool {
        if task.status != TASK_WATCHING {
            return match row.is_over() {
                true => look(arc, redactor, row, times, scan),
                false => Ok(()),
            };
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
            // A monitor can run before a restart reclaims the task.
            let since = job
                .moved_ms
                .max(task.claimed_at_ms.unwrap_or_default())
                .max(up_since_ms);
            let works = job.held.is_none() && (task.status == "running" || job.stuck.is_some());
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
            stop_look(arc, job)?;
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
            let turn = own_turn(arc, &history, &row.id, job.began_ms);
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
    } else if row.is_over() {
        look(arc, redactor, row, times, scan)?;
    }
    Ok(())
}

/// Forgets the look at what `job` had made, which it changes or which nobody waits for now.
fn stop_look(arc: &ArcStore, job: &mut HandOff) -> ouro_arc::Result<()> {
    let id = job.look.take().filter(|l| l.said.is_none());
    let Some(id) = id.and_then(|l| l.id) else {
        return Ok(());
    };
    if arc.get_scheduled_task(&id)?.is_some_and(is_due) {
        arc.cancel_scheduled_task(&id)?;
    }
    Ok(())
}

fn is_due(task: Record<ScheduledTask>) -> bool {
    matches!(task.body.status.as_str(), "active" | "running")
}

/// Has what finished job `row` made looked at once by someone who knows only what was asked, and
/// keeps what they found. One that takes as long as a job may be silent isn't waited for.
fn look(
    arc: &ArcStore,
    redactor: &SecretRedactor,
    row: &mut Row,
    (now_ms, up_since_ms, limit_ms): (u64, u64, u64),
    scan: &mut Scan,
) -> ouro_arc::Result<()> {
    let told = row.job.news.as_ref().map(|n| n.kind) == Some(Kind::Ended);
    let job = &mut row.job;
    let finished = job.ended.as_ref().filter(|e| e.stopped.is_none());
    let (Some(ended), Some(words), false) = (finished, &job.words, told) else {
        return Ok(());
    };
    let Some(look) = &mut job.look else {
        let places = fresh_look::places(&ended.text);
        let mut look = FirstLook {
            id: None,
            started_ms: now_ms,
            said: None,
        };
        let task = row.task.as_ref().filter(|_| !places.open.is_empty());
        let Some(task) = task else {
            look.said = Some(fresh_look::unseen("the job named nothing to open"));
            job.look = Some(look);
            return save_step(arc, row, None);
        };
        let id = fresh_look::id_for(&row.id, now_ms);
        let task = arc.wake_task(
            id.clone(),
            format!("First look: {}", gist(words)),
            fresh_look::prompt(words, &job.words_since, &places),
            resolve_task_trust(&task.body).as_str(),
            now_ms,
        );
        look.id = Some(id.clone());
        job.look = Some(look);
        save(arc, &[&*row], Some(&task))?;
        row.generation += 1;
        row.kept = row.job.clone();
        scan.fired.push(id);
        return Ok(());
    };
    let (Some(id), None) = (&look.id, &look.said) else {
        return Ok(());
    };
    let task = arc.get_scheduled_task(id)?;
    let claimed_ms = task.as_ref().and_then(|t| t.body.claimed_at_ms);
    let said = if task.is_some_and(is_due) {
        // The time the machine was off doesn't count.
        let since = (look.started_ms)
            .max(claimed_ms.unwrap_or_default())
            .max(up_since_ms);
        if now_ms.saturating_sub(since) < limit_ms {
            return Ok(());
        }
        arc.cancel_scheduled_task(id)?;
        let minutes = limit_ms / 60_000;
        fresh_look::unseen(&format!(
            "the one who was to try it wasn't done after {minutes} minutes"
        ))
    } else {
        let history = saved_history(arc, &format!("scheduled:{id}"));
        let found = ouro_core::turn::finished_reply(own_turn(arc, &history, id, 0));
        match found.filter(|t| !t.trim().is_empty() && t.trim() != ouro_core::SILENT_REPLY) {
            Some(found) => fresh_look::seen(&redactor.redact(&found)),
            None => {
                fresh_look::unseen("the one who was to try it stopped without saying what they saw")
            }
        }
    };
    look.said = Some(said);
    save_step(arc, row, None)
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
    // A wake comes from where its job does. Not knowing it is no reason to hold back the news.
    let job = rows.first().filter(|_| wake.is_some());
    let source = job.and_then(|row| arc.record_source(KIND_SCHEDULED_TASKS, &row.id).ok());
    let source = source.unwrap_or_default();
    arc.transaction(|tx| {
        for row in rows {
            let body = serde_json::to_value(&row.job)?;
            tx.cas_update(KIND_HAND_OFFS, &row.id, row.generation, &body)?;
        }
        if let Some(wake) = wake {
            let body = serde_json::to_value(wake)?;
            tx.put_record_from(KIND_SCHEDULED_TASKS, &wake.id, &body, &source)?;
        }
        Ok(())
    })
}

/// Tells the chat of job `id` that it stands still by a guess, unless a turn there reads it itself.
/// The guess can come after the turn that answered the message, and nothing else would wake the chat.
fn tell_guess(
    arc: &ArcStore,
    host: &Host,
    redactor: &SecretRedactor,
    id: &str,
    now_ms: u64,
) -> Result<(), String> {
    let (Some(job), Ok(Some(task))) = (of(arc, id), arc.get_scheduled_task(id)) else {
        return Ok(());
    };
    let trust = resolve_task_trust(&task.body);
    let untold = job.held_by_guess && job.holds != job.holds_told;
    if !untold || job.done || job.ended.is_some() || turn_that_may_hear(arc, &job.asker, trust) {
        return Ok(());
    }
    // A pause needs the requester, even when the finished work is going to another chat.
    let requester = who_asked(host, &job.asker, job.answer_to.as_ref(), trust)
        .or_else(|| host.asked_by(&job.asker, None, trust));
    let Some((sense, asked)) = requester else {
        return Ok(());
    };
    let at = ouro_arc::format_iso8601_utc(now_ms);
    let text = redactor.redact(&format!(
        "A job you handed off stands still. This was so at {at}.\n{}",
        job.hold_body(id)
    ));
    // The key makes a second try of the same news harmless.
    let (from, key) = (
        format!("scheduled:{id}"),
        format!("hold:{id}:{}", job.holds),
    );
    let about = about(&task.body, false);
    host.put_in_chat(&sense, &asked, (&from, trust), about, &key, &text)
        .map_err(|e| e.to_string())?;
    update(arc, id, |now, _| {
        now.holds_told = job.holds;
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
    if is_held(&row.id) {
        return Ok(());
    }
    let trust = resolve_task_trust(&task.body);
    let hears = |session: &str| turn_that_may_hear(arc, session, trust);
    if let Some(refused) = row.job.told_by_refusal() {
        if hears(refused) {
            return Ok(());
        }
        let woken = woken_in(arc, refused);
        if woken.as_ref().is_some_and(|task| task.status == "running") {
            return Ok(());
        }
        if sent_since_refused(arc, refused, &row.id, &row.job) {
            row.job.told(None);
            return save(arc, &[row], None);
        }
        // It failed. Run again, it would ask what this now tells in its place. One made to tell
        // something else still has that to tell.
        let asks = woken.filter(|task| asks_for(task, &row.id));
        if let Some(task) = asks.filter(|task| task.status == "active") {
            arc.cancel_scheduled_task(&task.id)?;
        }
    }
    // A sense that was since removed leaves the reminder to say it.
    let gone = |(sense, _): &mut (String, _)| host.is_some_and(|host| !host.has_sense(sense));
    row.job.asked.take_if(gone);
    if row.job.asked.is_none() {
        if hears(&row.job.asker) {
            return Ok(());
        }
        let to = row.job.answer_to.as_ref();
        row.job.asked = host.and_then(|host| who_asked(host, &row.job.asker, to, trust));
    }
    let what = match news.kind {
        Kind::Asks => ASKS,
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
        let so = redactor.redact(&format!("{what}. This was so at {true_at}."));
        let text = redactor.redact(&format!("{so}\n{body}"));
        let (from, key) = (
            format!("scheduled:{}", row.id),
            format!("job:{}:{}", row.id, row.job.news_n),
        );
        let about = about(&task.body, news.kind == Kind::Ended && news.stopped);
        if let Err(e) = host.put_in_chat(sense, asked, (&from, trust), about, &key, &text) {
            scan.errors.push(format!("job `{}`: {e}", row.id));
            return Ok(());
        }
        row.job.told(Some(so));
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
    // It goes to somebody else, or nowhere: nothing puts it in the asker's history.
    row.job.told(None);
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
pub(crate) fn job_of_wake(id: &str) -> Option<(&str, &str)> {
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

/// The reminder whose turn runs in `session`.
fn woken_in(arc: &ArcStore, session: &str) -> Option<ScheduledTask> {
    let id = job_in(session).filter(|id| id.starts_with("wake-"))?;
    Some(arc.get_scheduled_task(id).ok()??.body)
}

/// Whether the reminder `task` was made for a question of job `id`.
const ASKS: &str = "A job you handed off asks something";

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
    // What was only put in the chat counts when it holds this very question, and nothing else waits
    // to be told with it.
    let question = job
        .question
        .as_ref()
        .filter(|q| (job.news.as_ref()).is_some_and(|news| news.text == format!("It asks: {q}")));
    let question: Vec<_> = question.map_or(Vec::new(), |q| q.split_whitespace().collect());
    let asks = |text: &str| {
        let words: Vec<_> = text.split_whitespace().collect();
        !question.is_empty() && words.windows(question.len()).any(|said| said == question)
    };
    let put_there = |input: &Value, result: &str| {
        let receipt: Value = serde_json::from_str(result).unwrap_or_default();
        receipt["handed"] == true
            && receipt["sense"] == sense
            && receipt["conversation_id"] == conversation
            && input["text"].as_str().is_some_and(asks)
    };
    refused.is_some_and(|at| {
        let since = &history[at + 1..];
        (crate::deliveries(since).iter()).any(|sent| sent.is_to(sense, conversation))
            || crate::send_results(since)
                .any(|(input, result, error)| !error && put_there(input, result))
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
pub(super) fn answered(history: &[Message], head: &str) -> Option<bool> {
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

/// A turn that runs, for the jobs of its chat.
struct RunningTurn {
    turn: CancelToken,
    trust: Trust,
    /// It goes on after an answer to what it asked, or after the time for one.
    goes_on: bool,
    /// What one that [heeds its chat](InTurn::heeds_its_chat) has read.
    heeds: Option<Arc<AtomicU64>>,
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

/// Job `id` was cancelled: the command it is in ends now, and its turn reads why at its next step.
pub(crate) fn let_go_cancelled(arc: &ArcStore, id: &str) {
    forget_unsaved(arc, id, &mut one_word_at_a_time());
    if of(arc, id).is_none() {
        return;
    }
    if stands_still(arc, id) {
        let _ = update(arc, id, |job, _| {
            job.held = None;
            Ok(())
        });
    }
    let_go_ended(arc, id);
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
    let jobs = handed_off_in(arc, session, trust).into_iter();
    let jobs = jobs.filter(|(_, job)| asker.is_none_or(|friend| job.asked_for_by(friend)));
    // No command of a coding tool has it stand still, so the turn that answers sees to that one.
    let jobs = jobs.filter(|(_, job)| job.tool.is_none());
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

/// A job at work in a chat where somebody wrote something, for who asks a model whether it should
/// wait.
pub(crate) struct AtWork {
    pub(crate) id: String,
    pub(crate) job: String,
    /// What they wrote when they asked for it, and since.
    pub(crate) words: Vec<String>,
    /// What it, and each sub-agent of its, is doing now.
    pub(crate) calls: Vec<UnderWay>,
    heard: [u64; 4],
}

impl HandOff {
    /// Changes when the job is told something, or to wait or go on.
    fn heard(&self) -> [u64; 4] {
        let counts = [self.holds, self.waits, self.chat_n].map(u64::from);
        [self.held_seq, counts[0], counts[1], counts[2]]
    }
}

/// The jobs handed off in `session` that are at work and not waiting for anything. In a group, only
/// those `asker` asked for.
pub(crate) fn at_work(
    arc: &ArcStore,
    (session, trust): (&str, Trust),
    asker: Option<&str>,
) -> Vec<AtWork> {
    let works = |id: &str, job: &HandOff| {
        let task = arc.get_scheduled_task(id).ok().flatten();
        asker.is_none_or(|friend| job.asked_for_by(friend))
            && job.tool.is_none()
            && job.ended.is_none()
            && job.question.is_none()
            && job.held.is_none()
            // The first turn of one just handed off is still to start.
            && (job.began_ms == 0
                || task.is_some_and(|t| ["active", "running"].contains(&&*t.body.status)))
    };
    let jobs = handed_off_in(arc, session, trust).into_iter();
    let jobs = jobs.filter(|(id, job)| works(id, job));
    jobs.map(|(id, job)| AtWork {
        heard: job.heard(),
        calls: calls_of(arc, &id),
        words: job.words.into_iter().chain(job.words_since).collect(),
        job: job.job,
        id,
    })
    .collect()
}

/// The unfinished jobs on this machine that go by `name`, as the one who claimed an issue signs it:
/// theirs is the first `Ref` the job's words give, or they begin with the name. Another job can
/// mention that name as well, and a guest's isn't told of the agent's own work.
pub(crate) fn known_as(arc: &ArcStore, name: &str) -> Vec<String> {
    let goes_by = |job: &str| {
        let mut words = job.split_whitespace();
        let first = words.clone().next();
        let named = words.find(|word| *word == "Ref").and(words.next());
        [first, named]
            .into_iter()
            .flatten()
            .any(|word| word.trim_end_matches(['.', ',', ':', ';']) == name)
    };
    let elsewhere = arc.elsewhere();
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    jobs.filter(|rec| {
        let job = serde_json::from_value::<HandOff>(rec.body.clone());
        let Ok(job) = job
            .as_ref()
            .map(|job| (job.done, job.tool.is_some(), &job.job))
        else {
            return false;
        };
        // One that waits for a watch has ended its last turn, and still has the work.
        let works = |task: ScheduledTask| {
            matches!(task.status.as_str(), "active" | "running" | "watching")
                && resolve_task_trust(&task) == Trust::Family
                && !elsewhere(task.machine_id.as_deref())
        };
        let task = || arc.get_scheduled_task(&rec.id).ok().flatten();
        !job.0 && !job.1 && goes_by(job.2) && task().is_some_and(|task| works(task.body))
    })
    .map(|rec| rec.id)
    .collect()
}

fn calls_of(arc: &ArcStore, id: &str) -> Vec<UnderWay> {
    let pauses = pauses_of(arc, &format!("scheduled:{id}"));
    pauses.iter().flat_map(|pause| pause.under_way()).collect()
}

/// The message at `seq` in the journal, `words`, may mean that `seen` should wait, so it stands
/// still until its chat's agent decides. With `unsure`, only while it does something that can't be
/// undone. One that was told anything since `seen` has the newer word. Returns whether it stands
/// still because of this.
pub(crate) fn may_mean_wait(
    arc: &ArcStore,
    seen: &AtWork,
    (words, seq): (&str, u64),
    unsure: bool,
    now_ms: u64,
) -> bool {
    let id = &seen.id;
    let mut heard = one_word_at_a_time();
    let newest = heard.entry(turn_key(arc, &format!("scheduled:{id}")));
    let newest = newest.or_default();
    if newest.seq >= seq || (unsure && !calls_of(arc, id).iter().any(|call| call.cannot_undo)) {
        return false;
    }
    let saved = update(arc, id, |job, _| {
        let asks = job.question.is_some();
        if job.heard() != seen.heard || job.done || job.ended.is_some() || asks {
            return Ok(false);
        }
        job.held = Some(words.into());
        job.held_by_guess = true;
        job.held_seq = seq;
        job.waits += 1;
        job.holds += 1;
        job.moved_ms = now_ms;
        Ok(true)
    });
    // Nobody would be told of one that stands still unsaved, and the agent reads the message anyway.
    let held = saved.unwrap_or(false);
    if held {
        newest.seq = seq;
        keep_pace_now(arc, id, &mut heard);
    }
    held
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
        // What they say themselves replaces a guess.
        let changed = job.held.is_some() != wait || (wait && job.held_by_guess);
        if changed {
            job.held = wait.then(|| words.into());
            job.held_by_guess = false;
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

/// Has `cancel`, a turn in `session`, and its sub-agents stand still when they say to wait, and end
/// its commands when they say so. `stops` says whether the daemon is stopping, which leaves the turn
/// to the next one.
pub(crate) fn stands_still_when_told(
    arc: &ArcStore,
    session: &str,
    cancel: &CancelToken,
    stops: impl Fn() -> bool + Send + Sync + 'static,
) {
    let pause = Arc::new(Pause::new(stops));
    {
        let mut pauses = pauses();
        pauses.retain(|_, all| {
            all.retain(|pause| pause.strong_count() > 0);
            !all.is_empty()
        });
        let own = pauses.entry(turn_key(arc, session)).or_default();
        own.push(Arc::downgrade(&pause));
    }
    cancel.heed_pause(&pause);
    // Only now, so that no word that comes meanwhile is missed.
    if let Some(id) = session.strip_prefix("scheduled:") {
        keep_pace(arc, id);
    }
}

/// [`stands_still_when_told`] for a sub-agent started from `session` that goes on after a restart:
/// it stands still with its job, if it works for one.
pub(crate) fn sub_agent_stands_still_when_told(
    arc: &ArcStore,
    session: &str,
    cancel: &CancelToken,
    stops: impl Fn() -> bool + Send + Sync + 'static,
) {
    if let Some(id) = job_in(session) {
        stands_still_when_told(arc, &format!("scheduled:{id}"), cancel, stops);
    }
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
    reply_to: Option<Value>,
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
            reply_to: None,
            goes_on,
            read: Arc::default(),
        }
    }

    pub(crate) fn answering(mut self, to: Option<&ReplyTo>) -> Self {
        self.reply_to = to.map(ReplyTo::arguments);
        self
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
            if let (Some(wanted), Some(message)) = (&job.wanted, self.turn.message())
                && *wanted != Wanted::of(&message)
            {
                message.joined_by_another();
            }
        }
        let mut news = news(self.arc, &self.key.1, self.trust, history);
        news.extend(looks::news(
            self.arc,
            &self.key.1,
            self.reply_to.as_ref(),
            self.trust,
            history,
        ));
        news.iter().map(|text| self.redactor.redact(text)).collect()
    }

    /// Ends the hold. When the turn finished its work, what the model answered after is told; the
    /// rest is told by the next scan. `outcome` is how the turn ended, if it did.
    pub(crate) fn end(
        self,
        history: &[Message],
        outcome: Result<&TurnOutcome, &TurnError>,
        (model, cancel): (&str, &CancelToken),
        _now_ms: u64,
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
                of(self.arc, id).is_some_and(|job| is_own_turn(self.arc, key, id, job.began_ms))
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
            settle_own(self.arc, id, history, ended, refusal.as_ref());
        }
        if !refused {
            settle(self.arc, session, self.trust, history);
            looks::settle(
                self.arc,
                session,
                self.reply_to.as_ref(),
                self.trust,
                history,
            );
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
/// It is never equal to `read`, so the turn stops before a change.
fn unread(job: &HandOff, id: &str, read: u64, history: &[Message]) -> u64 {
    let mut said = job.said.iter().filter(|s| !s.woke);
    if read & 1 == 1 || said.any(|s| heard(history, id, s.n).is_none()) {
        u64::MAX
    } else {
        read | NEWS_WAITS
    }
}

/// Has a sub-agent that `turn` started from `session` stand still when that turn does, and heed
/// cancellation of the job. News belongs to the parent, not to the child's tool calls.
/// Answers with how much the job had read, for saved steps from earlier versions.
pub(crate) fn sub_agent_heeds(
    arc: &ArcStore,
    session: &str,
    turn: Option<&CancelToken>,
    cancel: &CancelToken,
) -> Option<u64> {
    if let Some(turn) = turn {
        cancel.heed_pause_of(turn);
    }
    let id = job_in(session)?;
    let key = turn_key(arc, &format!("scheduled:{id}"));
    let its_job = running_turns().get(&key).and_then(|turns| {
        let own = |t: &&RunningTurn| turn.is_none_or(|turn| t.turn.shares_mailbox(turn));
        let mut live = turns.iter().rev().filter(|t| !t.turn.is_abandoned());
        live.find_map(|t| t.heeds.clone().filter(|_| own(&t)))
    });
    let read = its_job?.load(Ordering::SeqCst);
    sub_agent_heeds_again(arc, session, read, cancel);
    Some(read)
}

/// The same for one that goes on after a restart. Earlier saved steps include what its parent
/// had read, but only cancellation stops the child's changes.
pub(crate) fn sub_agent_heeds_again(
    arc: &ArcStore,
    session: &str,
    _read: u64,
    cancel: &CancelToken,
) {
    if let Some(id) = job_in(session) {
        heeds(arc, id, cancel, |_, task| task.status == "cancelled");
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
    for (id, job) in handed_off_in(arc, session, trust) {
        let head = job.hold_head(&id);
        let tells = job.holds != job.holds_told && job.ended.is_none();
        if tells && answered(history, &head).is_none() {
            news.push(format!("{head}\n{}", job.hold_body(&id)));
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
    let _ = update(arc, id, |job, _| {
        job.said.retain(|s| heard(history, id, s.n) != Some(true));
        // An answer can finish before the scheduler settles the turn that asked.
        if !job.done && job.ended.is_none() {
            job.ended = ended;
            if let (Some(ended), Some(refusal)) = (&mut job.ended, refusal) {
                // As in [`went`]: only what it is told from now on starts it again.
                for said in &mut job.said {
                    said.held = true;
                }
                let turn = own_turn(arc, history, id, job.began_ms);
                ended.left = refusal.left(turn, job.said.len());
            }
        }
        Ok(())
    });
}

/// Marks what the model of a turn that finished in `session` answered after as told.
fn settle(arc: &ArcStore, session: &str, trust: Trust, history: &[Message]) {
    // Unsaved, it is told again: twice rather than never.
    for (id, job) in handed_off_in(arc, session, trust) {
        let hold = job.holds;
        if hold != job.holds_told && answered(history, &job.hold_head(&id)) == Some(true) {
            let _ = update(arc, &id, |job, _| {
                job.holds_told = hold;
                Ok(())
            });
        }
    }
    for (id, job) in asked_here(arc, session, trust) {
        let head = job.head(&id);
        if job.news.is_some() && answered_news(history, &id, &job) == Some(true) {
            let _ = update(arc, &id, |job, _| {
                if job.head(&id) == head {
                    job.told(Some(head.clone()));
                }
                Ok(())
            });
        }
    }
}

/// The unfinished jobs handed off in `session` that a turn with `trust` may hear of.
fn handed_off_in(arc: &ArcStore, session: &str, trust: Trust) -> Vec<(String, HandOff)> {
    unfinished(arc, trust, |job| job.asker == session)
}

/// Those whose news a turn in `session` reads there: a chat gets it as a message, unless a
/// question of the job refused it.
fn asked_here(arc: &ArcStore, session: &str, trust: Trust) -> Vec<(String, HandOff)> {
    unfinished(arc, trust, |job| {
        let refused = job.told_by_refusal() == Some(session);
        refused || job.asker == session && job.asked.is_none()
    })
}

/// The unfinished jobs like this that a turn with `trust` may hear of.
fn unfinished(
    arc: &ArcStore,
    trust: Trust,
    like: impl Fn(&HandOff) -> bool,
) -> Vec<(String, HandOff)> {
    let jobs = arc.list(KIND_HAND_OFFS).unwrap_or_default().into_iter();
    let jobs = jobs.filter_map(|rec| {
        let job: HandOff = serde_json::from_value(rec.body).ok()?;
        if job.done || !like(&job) {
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
    fn hand_off_reads_the_request_without_the_quote_and_notices_a_second_thread() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let record = |key: &str, thread: &str, words: &str| {
            let payload = json!({"sense_id":"imessage", "params":{
                "idempotency_key": key, "transport":"imessage", "conversation_id":"room",
                "thread_id":thread, "sender_external_id":"nora", "sent_at":1,
                "content_blocks":[{"kind":"text","text":words}],
                "attachments":[], "transport_meta":{"reply_to":{"message_id":thread,"text":"Buy now"}}
            }});
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "imessage",
                    idempotency_key: key,
                    payload: &payload,
                },
                1,
            )
            .unwrap();
        };
        record("first", "east", "Compare the fares.");
        record("second", "east", "Don't buy.");
        record("approval", "east", "Yes");
        arc.join_turn("approval", "second", 1).unwrap();
        assert_eq!(
            request_words(&arc, "first", &[], Some("approval"), false)
                .unwrap()
                .words
                .as_deref(),
            Some("Compare the fares.\nDon't buy.")
        );
        record("third", "west", "Check the bus instead.");
        arc.join_turn("first", "third", 2).unwrap();
        assert!(
            request_words(&arc, "first", &[], Some("approval"), false)
                .unwrap_err()
                .contains("answer_to")
        );
        let relay = json!({"sense_id":"imessage","params":{
            "idempotency_key":"news","transport":"imessage","conversation_id":"room",
            "thread_id":"east","sender_external_id":"nora","sent_at":1,
            "content_blocks":[{"kind":"text","text":"Job finished."}],
            "transport_meta":{"relay":{"from":"scheduled:trams"}}
        }});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: "news",
                payload: &relay,
            },
            2,
        )
        .unwrap();
        record("person", "west", "Compare the bus.");
        arc.join_turn("news", "person", 3).unwrap();
        let Request { words, to, .. } = request_words(&arc, "news", &[], None, false).unwrap();
        assert_eq!(words.as_deref(), Some("Compare the bus."));
        assert_eq!(to.unwrap()["in_reply_to"], "west");

        let mut look = relay;
        look["params"]["transport_meta"]["relay"] = json!({"from":"imessage:room","look":"first"});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: "first#look",
                payload: &look,
            },
            4,
        )
        .unwrap();
        assert!(
            request_words(&arc, "first#look", &[], None, false)
                .unwrap_err()
                .contains("answer_to")
        );
        // History restored the earlier request after the new turn opened with its correction.
        record("friday", "west", "Check Friday.");
        record("sunday", "west", "Actually, Sunday instead.");
        look["params"]["transport_meta"]["relay"] =
            json!({"from":"imessage:room","look":"sunday","also_look":["friday"]});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: "sunday#look",
                payload: &look,
            },
            5,
        )
        .unwrap();
        let words = request_words(&arc, "sunday#look", &[], None, false)
            .unwrap()
            .words;
        assert_eq!(
            words.as_deref(),
            Some("Check Friday.\nActually, Sunday instead.")
        );
    }

    #[test]
    fn a_telegram_request_reviewed_later_answers_the_message_not_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, parent, expected) in [(json!(5), json!("3"), "5"), (json!("6"), json!(3), "6")] {
            let key = format!("message-{id}");
            let look = format!("{key}#look");
            for (name, meta) in [
                (
                    &key,
                    json!({"message_id":id,"reply_to":{"message_id":parent}}),
                ),
                (&look, json!({"relay":{"from":"telegram:room","look":key}})),
            ] {
                let payload = json!({"sense_id":"telegram","params":{
                    "idempotency_key":name,"transport":"telegram","conversation_id":"room",
                    "sender_external_id":"nora","sent_at":1,"transport_meta":meta,
                    "content_blocks":[{"kind":"text","text":"Check the fare."}]
                }});
                arc.record_inbound(
                    &ouro_arc::InboundEvent {
                        transport: "telegram",
                        idempotency_key: name,
                        payload: &payload,
                    },
                    1,
                )
                .unwrap();
            }
            let to = request_words(&arc, &look, &[], None, false).unwrap().to;
            assert_eq!(to.unwrap()["in_reply_to"], expected);
        }
    }

    #[test]
    fn an_inherited_telegram_topic_is_not_an_inline_reply() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (key, meta) in [
            ("news", json!({"relay":{"from":"scheduled:trams"}})),
            (
                "question",
                json!({"message_id":"24","reply_to":{"message_id":"23"}}),
            ),
        ] {
            let payload = json!({"sense_id":"telegram","params":{
                "idempotency_key":key, "transport":"telegram", "conversation_id":"room",
                "thread_id":"9","sender_external_id":"nora","sent_at":1,
                "content_blocks":[{"kind":"text","text":"Check the fare."}],
                "transport_meta":meta
            }});
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "telegram",
                    idempotency_key: key,
                    payload: &payload,
                },
                1,
            )
            .unwrap();
        }
        arc.join_turn("news", "question", 2).unwrap();
        let Request {
            words,
            to: override_to,
            ..
        } = request_words(&arc, "news", &[], None, false).unwrap();
        assert_eq!(words.as_deref(), Some("Check the fare."));
        assert_eq!(override_to, None);
    }

    #[test]
    fn overriding_an_imessage_thread_leaves_no_fallback_to_it() {
        let mut asked: InboundParams = serde_json::from_value(json!({
            "transport":"imessage", "conversation_id":"room", "thread_id":"old",
            "idempotency_key":"in", "sender_external_id":"nora", "sent_at":1,
            "content_blocks":[], "attachments":[],
            "transport_meta":{"reply_to":{"message_id":"old"}}
        }))
        .unwrap();
        set_thread(&mut asked, Some("new"));
        assert_eq!(asked.transport_meta["reply_to"]["message_id"], "new");
        assert!(asked.thread_id.is_none());
        asked.thread_id = Some("old".into());
        set_thread(&mut asked, None);
        assert!(asked.transport_meta.get("reply_to").is_none());
        assert!(asked.thread_id.is_none());
    }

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

    /// What a job does after somebody else in the group told it something may be for either of them.
    #[test]
    fn a_job_that_somebody_else_told_something_is_no_longer_one_persons() {
        struct Nothing;
        impl ToolExecutor for Nothing {
            fn descriptors(&self) -> Vec<ToolDescriptor> {
                vec![ToolDescriptor::new("hand_off", "", json!({}))]
            }
            fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
                ToolOutcome::ok("{}")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let arc = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let task = arc.wake_task("job".into(), "Job".into(), "Work".into(), "family", 1);
        arc.put_record(
            KIND_SCHEDULED_TASKS,
            "job",
            &serde_json::to_value(task).unwrap(),
        )
        .unwrap();
        let by = |who: &str| Answering::new("m").sent_by(Some(who.into()));
        let job = HandOff {
            asker: "teams:group".into(),
            wanted: Some(Wanted::of(&by("nora"))),
            ..HandOff::default()
        };
        arc.put_record(KIND_HAND_OFFS, "job", &serde_json::to_value(&job).unwrap())
            .unwrap();
        let acts = || Arc::new(acting(&arc, "scheduled:job", Answering::new("j")));
        let tells = |who: &str, chat: &str| {
            let tools = asked_by(None, None, Some(&by(who)), None, &arc, Arc::new(Nothing));
            let call = ToolCall {
                id: "c".into(),
                name: "hand_off".into(),
                input: json!({"id": "job", "say": "A lamp too."}),
            };
            let ctx = ToolContext {
                bundle_id: "b".into(),
                session_id: chat.into(),
                trust: Trust::Friend,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            };
            tools.execute(&call, &ctx);
        };
        let redactor = SecretRedactor::new();
        let cancel = CancelToken::new();
        let running = acts();
        cancel.answers(Arc::clone(&running));
        let turn = InTurn::begin(
            &arc,
            &redactor,
            "scheduled:job",
            &cancel,
            Trust::Family,
            None,
            true,
        );
        // She tells it more herself, and a guest elsewhere can't tell it anything.
        tells("nora", "teams:group");
        tells("kit", "teams:kit");
        turn.news(&[]);
        assert_eq!(
            (acts().asked_by(), running.asked_by()),
            (Some("nora"), Some("nora"))
        );

        tells("kit", "teams:group");
        turn.news(&[]);
        assert_eq!(
            (acts().asked_by(), running.asked_by()),
            (Some(""), Some(""))
        );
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
        stands_still_when_told(arc, JOB, turn, || false);
        running.heeds_its_chat(turn);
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
        stands_still_when_told(&arc, "chat", &turn, || false);
        chat.heeds_its_chat(&turn);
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
        sub_agent_heeds(&arc, JOB, Some(&parent), &child);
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
        sub_agent_heeds(&arc, JOB, Some(&parent), &child);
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
    use crate::heart::asks;
    use ouro_core::{CancelToken, Message, ToolContext, Trust};
    use serde_json::json;

    #[test]
    fn only_the_original_private_family_chat_gets_a_jobs_backup_offer() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (n, (sense, meta)) in [
            ("imessage", json!({"is_group": true})),
            ("telegram", json!({"chat_type": "supergroup"})),
            ("teams", json!({"conversation_type": "groupChat"})),
            ("teams", json!({})),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("handoff-{n}");
            let private = meta == json!({});
            let job = json!({
                "asker": format!("{sense}:fictional-family"), "job": "Compare fares.",
                "answer_to": {"sense": sense, "conversation_id": "fictional-family"},
                "asked": [sense, {
                    "idempotency_key": "fictional-ask", "transport": sense,
                    "conversation_id": "fictional-family", "sender_external_id": "fictional-person",
                    "sent_at": 1, "content_blocks": [], "transport_meta": meta
                }]
            });
            arc.put_record(KIND_HAND_OFFS, &id, &job).unwrap();
            let gets_offer =
                |trust| super::family_report_to(&arc, &format!("scheduled:{id}"), trust).is_some();
            assert_eq!(gets_offer(Trust::Family), private);
            assert!(!gets_offer(Trust::Friend));
            assert!(!gets_offer(Trust::Stranger));
            let mut unrelated = job.clone();
            unrelated["answer_to"]["conversation_id"] = json!("unrelated-group");
            let other = format!("{id}-unrelated");
            arc.put_record(KIND_HAND_OFFS, &other, &unrelated).unwrap();
            assert!(
                super::family_report_to(&arc, &format!("scheduled:{other}"), Trust::Family)
                    .is_none()
            );
            let mut missing = job;
            missing.as_object_mut().unwrap().remove("asked");
            let other = format!("{id}-missing");
            arc.put_record(KIND_HAND_OFFS, &other, &missing).unwrap();
            assert!(
                super::family_report_to(&arc, &format!("scheduled:{other}"), Trust::Family)
                    .is_none()
            );
        }
        assert!(super::family_report_to(&arc, "habit:weekly", Trust::Family).is_none());
        assert!(super::family_report_to(&arc, "scheduled:unasked", Trust::Family).is_none());
    }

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
            let last = keys.iter().rev().find(|key| !asks::goes_on(Some(key)));
            assert_eq!(finished(&arc, id, last.copied()), over, "{keys:?}");
            assert!(finished(&arc, id, Some(own)), "{keys:?}");
        }
    }

    #[test]
    fn a_sub_agent_leaves_its_jobs_news_to_the_parent_but_heeds_cancellation() {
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
            room_bytes: None,
        };
        say(
            &arc,
            &ouro_core::redact::SecretRedactor::default(),
            9,
            &json!({"id": id, "say": "leave the file"}),
            &chat,
            None,
            &CancelToken::new(),
        )
        .unwrap();
        assert!(!works.has_unread_words() && !started_then.has_unread_words());
        let job = of(&arc, id).unwrap();
        assert_eq!(unread(&job, id, 4 << 1, &[]), u64::MAX);

        // As an older version leaves it, which the sub-agent goes on after.
        let old = update(&arc, id, |job, _| {
            job.chat_n = 0;
            Ok(())
        });
        old.unwrap();
        let resumed = sub_agent(2 << 1);
        assert!(!resumed.has_unread_words());
        assert!(!sub_agent(u64::MAX).has_unread_words());
        arc.cancel_scheduled_task(id).unwrap();
        assert!(works.has_unread_words());
        assert!(started_then.has_unread_words());
        assert!(resumed.has_unread_words());
        assert!(sub_agent(u64::MAX).has_unread_words());
    }
}
