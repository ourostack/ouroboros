//! Which of the lines kept from what people said ([`crate::heart::daily`]) a turn may see.

use super::MemoryTools;
use crate::heart::hand_off;
use crate::recent_exchange::family_alone;
use crate::sense_bridge::transport_in;
use ouro_arc::KIND_KEPT_WORDS;
use ouro_core::waiting::BESIDE;
use ouro_core::{Message, ToolContext, Trust};
use serde_json::Value;
use std::collections::HashMap;

/// How the session of a scheduled task or a handed-off job begins.
const SCHEDULED: &str = "scheduled:";

/// Leaves the lines whose words or writer hold every word of `query` or, if none does, any word of
/// it or of `also`, the other words the caller offers.
/// A line holds a word when one of its own starts with it: "plan" finds "plans", not "airplane".
pub(super) fn only_matching(lines: &mut HashMap<String, Value>, query: &str, also: &[String]) {
    let words = |text: &str| -> Vec<String> {
        let words = text.split(|c: char| !c.is_alphanumeric());
        let words = words.filter(|word| !word.is_empty());
        words.map(str::to_lowercase).collect()
    };
    let wanted = words(query);
    let said = |line: &Value| {
        let parts = [&line["who"], &line["words"]];
        words(
            &parts
                .map(|part| part.as_str().unwrap_or_default())
                .join(" "),
        )
    };
    let holds = |said: &[String], word: &String| said.iter().any(|w| w.starts_with(word));
    let holds_all = |line: &Value| {
        let said = said(line);
        wanted.iter().all(|word| holds(&said, word))
    };
    if lines.values().any(holds_all) {
        lines.retain(|_, line| holds_all(line));
    } else {
        let any = words(&format!("{query} {}", also.join(" ")));
        lines.retain(|_, line| {
            let said = said(line);
            any.iter().any(|word| holds(&said, word))
        });
    }
}

impl MemoryTools {
    /// The lines kept from what people said ([`crate::heart::daily`]), by id: in every chat, or
    /// in `session` alone.
    pub(super) fn kept_words(
        &self,
        session: Option<&str>,
    ) -> Result<HashMap<String, Value>, String> {
        let lines = self.store.list(KIND_KEPT_WORDS);
        Ok(lines
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|line| session.is_none_or(|s| line.body["session"] == s))
            .map(|line| (line.id, line.body))
            .collect())
    }

    /// The chat whose lines alone this turn may see, or `None` when it may see every chat's: a
    /// guest's turn stays in its own chat, and so does work that someone below Family reads.
    pub(super) fn only_chat(&self, ctx: &ToolContext) -> Result<Option<String>, String> {
        let started = ctx.starting_session();
        let (made_in, sent_to) = self.works_for(started)?;
        let chat = made_in.clone().unwrap_or_else(|| started.into());
        // A sub-agent's session is `parent/id`, and what it finds goes to the parent's chat. Who
        // reads a side turn's answer, `whole` knows by the side turn's own session.
        let turn = (0..ctx.subagent_depth).fold(ctx.session_id.as_str(), |turn, _| {
            turn.rsplit_once('/').map_or(turn, |(parent, _)| parent)
        });
        let whole = self.steering.as_ref().is_none_or(|s| s.whole(turn));
        let mut mixed = ctx.trust.is_guest() || (ctx.trust == Trust::Family && !whole);
        if made_in.as_deref() == Some(started) && !started.starts_with(SCHEDULED) {
            return Ok(mixed.then_some(chat));
        }
        // Nobody reads a job itself. What it finds goes where it was made and where it is sent, and
        // a chat whose readers aren't known counts as one that others read.
        let mut others_read = Vec::new();
        let mut answers_there = false;
        for to in sent_to {
            // A thread is sent to by the name of its room.
            let thread = chat
                .strip_prefix(&to)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('#'));
            if thread {
                answers_there = true;
                mixed |= self.family_alone(&to)? == Some(false);
            } else if self.family_alone(&to)? != Some(true) {
                others_read.push(to);
            }
        }
        if made_in.is_some() {
            // The agent's own work can come from a place that isn't a chat, such as this machine.
            let no_chat = ctx.trust == Trust::Own && !answers_there && !chat.starts_with(SCHEDULED);
            mixed |= !self.family_alone(&chat)?.unwrap_or(no_chat);
        }
        if mixed {
            others_read.push(chat);
        }
        others_read.sort();
        others_read.dedup();
        Ok(match others_read.len() {
            0 => None,
            1 => others_read.pop(),
            // Neither chat may see the other's lines.
            _ => Some(String::new()),
        })
    }

    /// The chat that `session` works for, and the chats its tasks write to: `session` itself, or
    /// for a scheduled task or a handed-off job, the chat it was made in, if it was made in one.
    fn works_for(&self, session: &str) -> Result<(Option<String>, Vec<String>), String> {
        let mut chat = session.to_string();
        let (mut seen, mut sent_to) = (Vec::new(), Vec::new());
        while let Some(id) = chat.strip_prefix(SCHEDULED).map(str::to_string) {
            let task = self.store.get_scheduled_task(&id);
            let Some(task) = task.map_err(|e| e.to_string())?.map(|task| task.body) else {
                break;
            };
            let mut to = |sense: Option<&str>, conversation: Option<&str>| {
                if let (Some(sense), Some(conversation)) = (sense, conversation) {
                    sent_to.push(format!(
                        "{}:{conversation}",
                        transport_in(&self.bundle_root, sense)
                    ));
                }
            };
            to(
                task.target_sense.as_deref(),
                task.target_conversation_id.as_deref(),
            );
            if let Some(answer) = hand_off::of(&self.store, &id).and_then(|job| job.answer_to) {
                to(
                    hand_off::text(&answer, "sense"),
                    hand_off::text(&answer, "conversation_id"),
                );
            }
            seen.push(id);
            let Some(made_in) = task.created_by_session else {
                return Ok((None, sent_to));
            };
            let made_in = made_in.split("/sub-").next().unwrap_or_default();
            chat = made_in.strip_suffix(BESIDE).unwrap_or(made_in).into();
            if seen.iter().any(|id| chat == format!("{SCHEDULED}{id}")) {
                break;
            }
        }
        Ok((Some(chat), sent_to))
    }

    /// Whether only Family reads `chat`, by its newest saved turn; `None` when that isn't known. A
    /// thread or side turn there that others read says so for the whole chat, unless the chat's own
    /// turn began after it.
    fn family_alone(&self, chat: &str) -> Result<Option<bool>, String> {
        if chat.starts_with(SCHEDULED) {
            return Ok(None);
        }
        let own = self.saved_alone(chat)?;
        let alone_since = own.and_then(|(alone, began)| began.filter(|_| alone));
        let threads = format!("{chat}#");
        for thread in self.store.sessions().map_err(|e| e.to_string())? {
            if thread.starts_with(&threads)
                && let Some((false, began)) = self.saved_alone(&thread)?
                && (began.is_none() || alone_since <= began)
            {
                return Ok(Some(false));
            }
        }
        Ok(own.map(|(alone, _)| alone))
    }

    fn saved_alone(&self, session: &str) -> Result<Option<(bool, Option<u64>)>, String> {
        let saved = self.store.session_history_blob(session);
        let Some(saved) = saved.map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let history: Vec<Message> = serde_json::from_str(&saved).map_err(|e| e.to_string())?;
        Ok(family_alone(&history))
    }
}
