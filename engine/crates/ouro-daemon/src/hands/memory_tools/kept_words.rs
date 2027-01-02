//! Which of the lines kept from what people said ([`crate::heart::daily`]) a turn may see.

use super::MemoryTools;
use crate::heart::hand_off;
use crate::recent_exchange::family_alone;
use crate::sense_bridge::transport_in;
use ouro_arc::{
    Candidates, FoundAs, HitSource, KIND_KEPT_WORDS, MAX_MEMORY_LIMIT, MemoryHit,
    MemorySearchOptions,
};
use ouro_core::waiting::BESIDE;
use ouro_core::{Message, ToolContext, Trust};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// How the session of a scheduled task or a handed-off job begins.
const SCHEDULED: &str = "scheduled:";
/// How the session of a chat with another agent begins.
const PEER_CHATS: &str = "a2a:";

/// The words in `text`, lowercased.
fn words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !c.is_alphanumeric());
    let words = words.filter(|word| !word.is_empty());
    words.map(str::to_lowercase).collect()
}

/// The ids of the lines whose words or writer hold every word of `query` or, if none does, any of
/// them, and whether it was every word. A line holds a word when one of its own starts with it:
/// "plan" finds "plans", not "airplane".
fn matching<'a>(lines: &'a HashMap<String, Value>, query: &str) -> (HashSet<&'a str>, bool) {
    let wanted = words(query);
    if wanted.is_empty() {
        return (HashSet::new(), false);
    }
    let held = |line: &Value| {
        let said = [&line["who"], &line["words"]].map(|part| part.as_str().unwrap_or_default());
        let said = words(&said.join(" "));
        let holds = |word: &&String| said.iter().any(|w| w.starts_with(word.as_str()));
        wanted.iter().filter(holds).count()
    };
    let held: Vec<_> = lines.iter().map(|(id, line)| (id, held(line))).collect();
    let all = held.iter().any(|(_, n)| *n == wanted.len());
    let least = if all { wanted.len() } else { 1 };
    let ids = held.into_iter().filter(|(_, n)| *n >= least);
    (ids.map(|(id, _)| id.as_str()).collect(), all)
}

/// Kept lines as their own chat saw them, newest first: `direct` ones match the query, or are
/// listed without one, and `close` ones match only its other words.
#[derive(Default)]
pub(super) struct Public {
    direct: Vec<MemoryHit>,
    close: Vec<MemoryHit>,
    /// Whether `direct` lines hold every word asked for.
    every_word: bool,
}

impl Public {
    /// Puts the lines among `found`: direct ones by their day among the direct hits, close ones
    /// last.
    pub(super) fn join(&self, found: &mut Candidates) {
        let mut newest = found.newest;
        for line in &self.direct {
            let older =
                |hit: &MemoryHit| hit.found_as.is_some() || hit.updated_at_ms < line.updated_at_ms;
            let at = found.hits.iter().position(older);
            let at = at.unwrap_or(found.hits.len());
            found.hits.insert(at, line.clone());
            newest = newest.map(|n| n + usize::from(n >= at));
            if self.every_word
                && newest.is_none_or(|n| found.hits[n].updated_at_ms < line.updated_at_ms)
            {
                newest = Some(at);
            }
        }
        found.newest = newest;
        found.hits.extend(self.close.iter().cloned());
    }
}

/// Cuts `hits` to `limit`, and says whether any went. The last one that isn't a warning goes
/// first, but never the first hit.
pub(super) fn fit(hits: &mut Vec<MemoryHit>, limit: usize) -> bool {
    let cut = hits.len() > limit;
    while hits.len() > limit {
        let warns = |hit: &MemoryHit| hit.found_as == Some(FoundAs::Warning);
        let spare = hits.iter().rposition(|hit| !warns(hit));
        hits.remove(spare.filter(|at| *at > 0).unwrap_or(hits.len() - 1));
    }
    cut
}

impl MemoryTools {
    /// The lines kept from what people said ([`crate::heart::daily`]), by id: in every chat, or
    /// in `session` alone. A line kept from another agent doesn't say whose ask it was, so a turn
    /// that may see one chat alone gets none of them.
    pub(super) fn kept_words(
        &self,
        session: Option<&str>,
    ) -> Result<HashMap<String, Value>, String> {
        let lines = self.store.list(KIND_KEPT_WORDS);
        Ok(lines
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|line| {
                session.is_none_or(|s| line.body["session"] == s && !s.starts_with(PEER_CHATS))
            })
            .map(|line| (line.id, line.body))
            .collect())
    }

    /// The lines of `kept` that `query` or the words of `also` find in what their chat saw, or all
    /// of them without a query. Listing them leaves the private note out of scores, warning labels
    /// and recency too, and each hit holds only the words and their writer.
    pub(super) fn public_lines(
        &self,
        kept: &HashMap<String, Value>,
        query: Option<&str>,
        also: &[String],
        options: &MemorySearchOptions,
        passes: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Public, String> {
        let (direct, every_word) = match query {
            Some(query) => matching(kept, query),
            None => (kept.keys().map(String::as_str).collect(), false),
        };
        let mut close = match query {
            Some(_) => matching(kept, &also.join(" ")).0,
            None => HashSet::new(),
        };
        close.retain(|id| !direct.contains(id));
        let listed = |ids: &HashSet<&str>, found_as: Option<FoundAs>| {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let options = MemorySearchOptions {
                kinds: vec![KIND_KEPT_WORDS.into()],
                // `fit` cuts these to what was asked for, after any model has read them.
                limit: MAX_MEMORY_LIMIT,
                ..options.clone()
            };
            let keep = |hit: &MemoryHit| ids.contains(hit.id.as_str()) && passes(hit);
            let hits = self.store.look_up(None, &options, &keep);
            let mut hits = hits.map_err(|e| e.to_string())?;
            for hit in &mut hits {
                let said = |field: &str| {
                    let said = kept.get(&hit.id).and_then(|line| line[field].as_str());
                    self.redactor.redact(said.unwrap_or_default())
                };
                (hit.title, hit.snippet) = (said("who"), said("words"));
                hit.found_as = found_as;
                hit.newer_entry = None;
                // It holds the private note.
                hit.source = HitSource::default();
            }
            Ok::<_, String>(hits)
        };
        Ok(Public {
            direct: listed(&direct, None)?,
            close: listed(&close, Some(FoundAs::Close))?,
            every_word,
        })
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
