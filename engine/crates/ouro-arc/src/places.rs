//! Where each message of a conversation belongs, so the agent's copies on several machines can
//! keep one conversation between them.
//!
//! A message gets its place the first time it is saved: when its turn began, which turn, and how
//! far into it. The place never changes, so copies that have the same messages have them in the
//! same order, however they arrived. Each save is compared with what was stored. By that, what
//! was added, changed or dropped is recorded as it happens, and joining two copies
//! never has to guess why one lacks something.

use ouro_core::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// What is known of one stored message beside what it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    at: String,
    /// How often it was changed since it was first saved.
    #[serde(default)]
    changed: u64,
    hash: String,
    /// The generation it came from another copy at; 0 when it was said here.
    #[serde(default)]
    since: u64,
    /// The hash it had until another copy's change came, and the generation of that. A writer
    /// that began before it still has the old one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    were: Vec<(u64, String)>,
}

impl Row {
    fn new(at: String, hash: String) -> Self {
        Self {
            at,
            changed: 0,
            hash,
            since: 0,
            were: Vec::new(),
        }
    }

    /// The hash a writer that last saw generation `seen` knows this message by.
    fn as_seen(&self, seen: u64) -> &str {
        let later = self.were.iter().find(|(at, _)| *at > seen);
        later.map_or(&self.hash, |(_, hash)| hash)
    }
}

/// A conversation's rows, kept beside its history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Places {
    /// The history's generation these belong to.
    pub generation: u64,
    /// The generation of the last save by a writer that had seen everything stored.
    pub whole: u64,
    /// The turn last begun here. No other copy adds to it.
    own: String,
    rows: Vec<Row>,
    /// The place of each message that was dropped, and, when another copy dropped it, what it
    /// was and at which generation: a writer that began before that still has it.
    gone: BTreeMap<String, Option<(u64, Row)>>,
}

/// One conversation as another copy has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedHistory {
    pub session: String,
    messages: Vec<SharedMessage>,
    gone: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SharedMessage {
    at: String,
    changed: u64,
    message: Message,
}

/// What a writer saves, seen against what is stored.
pub(crate) struct Saved {
    pub messages: Vec<Message>,
    pub places: Places,
}

fn hash(message: &Message) -> String {
    let text = serde_json::to_string(message).unwrap_or_default();
    let digest = Sha256::digest(text.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `message` begins something, as opposed to going on with the turn before it.
fn begins(message: &Message) -> bool {
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    message.proactive_outbound || message.role == Role::User && !message.content.iter().any(result)
}

fn calls(message: &Message) -> bool {
    message.role == Role::Assistant && message.has_tool_use()
}

/// When the turn `message` opens began, by the harness's own evidence.
fn began(message: &Message) -> u64 {
    let Some(ContentBlock::Text { text, .. }) = message.content.first() else {
        return 0;
    };
    if message.role != Role::User || !text.starts_with("<turn_context ") {
        return 0;
    }
    text.lines()
        .find_map(|l| l.strip_prefix("time_utc:"))
        .and_then(|t| crate::parse_iso8601_utc_ms(t.trim()).ok())
        .unwrap_or(0)
}

/// `<when its turn began>-<turn>-<how far into it>-<message>`, so places sort as text. A dropped
/// message's place in `gone` is never given again.
fn place(
    before: Option<&str>,
    own: &mut String,
    message: &Message,
    gone: &BTreeMap<String, Option<(u64, Row)>>,
) -> String {
    let hash = hash(message);
    let parts: Vec<&str> = before.unwrap_or_default().split('-').collect();
    if let [ms, turn, n, _] = parts[..]
        && !begins(message)
        && *own == format!("{ms}-{turn}")
    {
        let mut n = n.parse::<u64>().unwrap_or(0) + 1;
        while gone.contains_key(&format!("{own}-{n:06}-{hash}")) {
            n += 1;
        }
        return format!("{own}-{n:06}-{hash}");
    }
    let last = parts[0].parse::<u64>().unwrap_or(0);
    let mut ms = began(message).max(last + 1);
    while gone.contains_key(&format!("{ms:013}-{hash}-000000-{hash}")) {
        ms += 1;
    }
    *own = format!("{ms:013}-{hash}");
    format!("{own}-000000-{hash}")
}

/// `later` is `message`, perhaps with guidance added at its end or taken out of the conversation.
fn grew_from(later: &Message, message: &Message) -> bool {
    later.role == message.role
        && !message.content.is_empty()
        && later.content.starts_with(&message.content)
}

impl Places {
    /// The places for a history stored without any, or changed by a build that keeps none:
    /// `known` says what they were before that.
    pub(crate) fn derive(messages: &[Message], generation: u64, known: Option<Self>) -> Self {
        let mut out = known.unwrap_or_default();
        let rows = std::mem::take(&mut out.rows);
        let mut next = 0;
        for message in messages {
            let hash = hash(message);
            let found = (next..rows.len()).find(|&k| rows[k].hash == hash);
            let row = if let Some(k) = found {
                next = k + 1;
                rows[k].clone()
            } else {
                let before = out.rows.last().map(|r| r.at.as_str());
                Row::new(place(before, &mut out.own, message, &out.gone), hash)
            };
            out.rows.push(row);
        }
        out.generation = generation;
        out.whole = generation;
        out
    }

    /// The stored messages as a writer that last saw generation `seen` has them, in order.
    /// Those dropped elsewhere since then come without what they say.
    fn seen<'a>(&'a self, old: &'a [Message], seen: u64) -> Vec<(&'a Row, Option<&'a Message>)> {
        let here = self.rows.iter().zip(old.iter().map(Some));
        let dropped = self.gone.values().flatten();
        let dropped = dropped.filter_map(|(at, row)| (*at > seen).then_some((row, None)));
        let mut all: Vec<_> = here.chain(dropped).collect();
        all.retain(|(row, _)| row.since <= seen);
        all.sort_by(|(a, _), (b, _)| a.at.cmp(&b.at));
        all
    }

    /// What `new` makes of the stored history `old`, whose places these are. The writer last
    /// saw generation `seen`: what came from another copy after that is news to it, and stays.
    pub(crate) fn save(&self, old: &[Message], new: &[Message], seen: u64) -> Saved {
        let known = self.seen(old, seen);
        let mut out = self.clone();
        out.rows.clear();
        // The writer goes on from the generation after this one, which nobody else can load
        // when there was news. So its next save is known to lack the same news.
        let all = seen == self.generation;
        out.generation += if all { 1 } else { 2 };
        // Another copy may trim a turn that is still under way here. It then begins again, as a
        // new turn, whole.
        let ours = |at: &str| !self.own.is_empty() && at.starts_with(&self.own);
        let trimmed = |(row, was): &(&Row, Option<_>)| was.is_none() && ours(&row.at);
        let again = known
            .iter()
            .any(trimmed)
            .then(|| new.iter().rposition(begins));
        let again = again.flatten().unwrap_or(new.len());
        let mut kept: Vec<(Row, Message)> = Vec::with_capacity(new.len());
        // Dropped elsewhere, and still in what the writer has.
        let mut held = BTreeSet::new();
        let mut next = 0;
        let mut last: Option<String> = None;
        for (j, message) in new.iter().enumerate() {
            let hash = hash(message);
            // The nearest, since a later one may say the same.
            let old = if j < again { next } else { known.len() };
            let found = (old..known.len()).find(|&k| {
                let (row, was) = known[k];
                let seen_as = row.as_seen(seen);
                seen_as == hash
                    || was.is_some_and(|was| {
                        grew_from(message, was) || seen_as != row.hash && grew_from(was, message)
                    })
            });
            let found = found.or_else(|| {
                // Changed in some other way: nothing later says what stood here.
                let was = known.get(old)?.1?;
                let gone_on = new[j + 1..].iter().any(|n| n == was || grew_from(n, was));
                (was.role == message.role && !gone_on && next + new.len() - j >= known.len())
                    .then_some(next)
            });
            let Some(k) = found else {
                let at = place(last.as_deref(), &mut out.own, message, &out.gone);
                last = Some(at.clone());
                kept.push((Row::new(at, hash), message.clone()));
                continue;
            };
            next = k + 1;
            let (row, was) = known[k];
            last = Some(row.at.clone());
            let Some(was) = was else {
                held.insert(row.at.clone());
                continue;
            };
            let mut row = row.clone();
            let mut now = if row.as_seen(seen) == hash {
                was.clone()
            } else {
                message.clone()
            };
            if row.as_seen(seen) != row.hash && now.removed.is_none() {
                now.removed.clone_from(&was.removed);
            }
            if now != *was {
                row.changed += 1;
                row.hash = self::hash(&now);
            }
            // As this writer has it still, until it loads the history again.
            row.were.clear();
            if row.hash != hash {
                row.were.push((out.generation, hash));
            }
            kept.push((row, now));
        }
        let still: BTreeSet<&str> = kept.iter().map(|(r, _)| r.at.as_str()).collect();
        for (row, was) in known {
            if was.is_some() && !still.contains(row.at.as_str()) {
                out.gone.insert(row.at.clone(), None);
            }
        }
        for (at, dropped) in &mut out.gone {
            match dropped {
                Some((since, _)) if held.contains(at) => *since = out.generation,
                _ => *dropped = None,
            }
        }
        if all {
            out.whole = out.generation;
        }
        // An approval goes on from the call at the history's end, so nothing may come after that.
        // What is left out here is heard again once the call has its result.
        let end = last.filter(|_| new.last().is_some_and(calls));
        let news = (self.rows.iter().zip(old)).filter(|(r, _)| r.since > seen);
        let news = news.filter(|(r, _)| end.as_ref().is_none_or(|end| r.at < *end));
        kept.extend(news.map(|(r, m)| {
            let mut row = r.clone();
            row.since = out.generation;
            (row, m.clone())
        }));
        out.with(kept)
    }

    fn with(mut self, mut kept: Vec<(Row, Message)>) -> Saved {
        kept.sort_by(|(a, _), (b, _)| a.at.cmp(&b.at));
        let messages;
        (self.rows, messages) = kept.into_iter().unzip();
        Saved {
            messages,
            places: self,
        }
    }

    /// The stored history `mine` with all that `theirs` adds, or `None` when that is nothing.
    pub(crate) fn join(&self, mine: &[Message], theirs: &SharedHistory) -> Option<Saved> {
        let mut out = self.clone();
        out.generation += 1;
        for at in &theirs.gone {
            let mine = self.rows.iter().find(|r| r.at == *at);
            let mine = mine.map(|r| (out.generation, r.clone()));
            out.gone.entry(at.clone()).or_insert(mine);
        }
        let mut all: BTreeMap<String, (Row, Message)> = (self.rows.iter().zip(mine))
            .map(|(r, m)| (r.at.clone(), (r.clone(), m.clone())))
            .collect();
        for one in &theirs.messages {
            let mut row = Row::new(one.at.clone(), hash(&one.message));
            (row.changed, row.since) = (one.changed, out.generation);
            let have = all.get(&one.at).map(|(r, _)| r);
            if let Some(have) = have {
                if (have.changed, &have.hash) >= (row.changed, &row.hash) {
                    continue;
                }
                row.since = have.since;
                row.were.clone_from(&have.were);
                row.were.push((out.generation, have.hash.clone()));
            }
            all.insert(one.at.clone(), (row, one.message.clone()));
        }
        all.retain(|at, _| !out.gone.contains_key(at));
        let joined = out.with(all.into_values().collect());
        let same = joined.places.rows == self.rows && joined.places.gone == self.gone;
        (!same).then_some(joined)
    }

    /// The same for two copies that hold the same conversation.
    pub(crate) fn digest(&self) -> String {
        let mut all = Sha256::new();
        for row in &self.rows {
            all.update(format!("{} {} {}\n", row.at, row.changed, row.hash));
        }
        for at in self.gone.keys() {
            all.update(format!("gone {at}\n"));
        }
        all.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(crate) fn share(&self, session: &str, messages: Vec<Message>) -> SharedHistory {
        let rows = self.rows.iter().zip(messages);
        let mut messages: Vec<SharedMessage> = rows
            .map(|(row, message)| SharedMessage {
                at: row.at.clone(),
                changed: row.changed,
                message,
            })
            .collect();
        // A call without its result yet goes with it, next time.
        if messages.last().is_some_and(|m| calls(&m.message)) {
            messages.pop();
        }
        SharedHistory {
            session: session.into(),
            messages,
            gone: self.gone.keys().cloned().collect(),
        }
    }
}
