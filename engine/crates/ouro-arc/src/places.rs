//! Where each message of a conversation belongs, so the agent's copies on several machines can
//! keep one conversation between them.
//!
//! Every message has a key of its own ([`ouro_core::MessageKey`]), so nothing here guesses which
//! message is which from what it says. The first time one is saved it gets a place: when its turn
//! began, which turn, and how far into it. Copies that have the same messages have them in the
//! same order, however they arrived. Dropping a message is written down too, so a copy that
//! lacks one can be told from a copy that never had it.
//!
//! Joining takes the later word on each message, and which word is later never depends on who
//! asks. So copies may join in any order, any number of times.

use ouro_core::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// How long a dropped message is remembered, for a copy that was away and still has it.
const REMEMBERED_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// What is known of one message beside what it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    key: String,
    at: String,
    /// Odd: here. Each drop, and each return after one, adds one.
    life: u64,
    /// How often its content was changed, and how often it was taken out of the conversation or
    /// put back.
    #[serde(default)]
    edits: u64,
    #[serde(default)]
    marks: u64,
    /// Of its content.
    hash: String,
    /// The generation it came from another copy at, and the one another copy last changed it at.
    /// A writer that began before that doesn't know.
    #[serde(default)]
    since: u64,
    #[serde(default)]
    touched: u64,
}

/// A message that was dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Gone {
    at: String,
    /// Even.
    life: u64,
    /// The last place in its turn that whoever dropped it knew of.
    upto: String,
    /// When the conversation's latest turn began, then.
    dropped_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    row: Row,
    message: Message,
}

/// A conversation's rows, kept beside its history.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Places {
    /// The history's generation these belong to.
    pub generation: u64,
    /// What the last save here returned. A writer that began before it is out of date.
    pub saved: u64,
    /// The same for two copies that hold the same conversation.
    pub digest: String,
    /// The turn last begun here. No other copy adds to it.
    own: String,
    /// One per message of the history, in order.
    rows: Vec<Row>,
    gone: BTreeMap<String, Gone>,
    /// Messages from other copies that belong after a call waiting for approval. The turn goes
    /// on from that call at the history's end, so they join the history once it has its result.
    held: Vec<Entry>,
}

/// One conversation as another copy has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedHistory {
    pub session: String,
    messages: Vec<Entry>,
    gone: BTreeMap<String, Gone>,
}

impl SharedHistory {
    /// Whether every count in it could be one. At the very top a drop could no longer be told
    /// from a return, and two copies would trade them forever.
    pub(crate) fn is_sound(&self) -> bool {
        const MOST: u64 = 1 << 53;
        let row = |r: &Row| r.life < MOST && r.edits < MOST && r.marks < MOST;
        self.messages.iter().all(|e| row(&e.row))
            && self
                .gone
                .values()
                .all(|g| g.life < MOST && g.dropped_ms < MOST)
    }

    /// A history that no store has yet, whole. A turn that read it before it was joined in can
    /// still save.
    pub fn unstored(session: &str, messages: &[Message]) -> Self {
        let mut kept = Places::default().catch_up(messages, 0);
        Self {
            session: session.into(),
            messages: kept.places.all(&kept.messages),
            gone: BTreeMap::new(),
        }
    }
}

/// A history and its places.
#[derive(Default)]
pub(crate) struct Kept {
    pub messages: Vec<Message>,
    pub places: Places,
}

fn hash(parts: &[&str]) -> String {
    let mut all = Sha256::new();
    for part in parts {
        all.update(part.as_bytes());
        all.update([0]);
    }
    all.finalize()[..10]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn content_hash(message: &Message) -> String {
    let said = serde_json::to_string(&(message.role, &message.content)).unwrap_or_default();
    hash(&[&said])
}

fn is_result(message: &Message) -> bool {
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    message.role == Role::User && message.content.iter().any(result)
}

/// Whether `message` begins something, as opposed to going on with the turn before it.
fn begins(message: &Message) -> bool {
    message.proactive_outbound || message.role == Role::User && !is_result(message)
}

fn calls(message: &Message) -> bool {
    message.role == Role::Assistant && message.has_tool_use()
}

/// When `message` was said, by the harness's own evidence.
fn began(message: &Message) -> u64 {
    let context = match message.content.first() {
        Some(ContentBlock::Text { text, .. })
            if message.role == Role::User && text.starts_with("<turn_context ") =>
        {
            text.lines()
                .find_map(|l| l.strip_prefix("time_utc:"))
                .and_then(|t| crate::parse_iso8601_utc_ms(t.trim()).ok())
        }
        _ => None,
    };
    // The key has the millisecond; the context, which older builds also gave, only the second.
    message.key.said_at_ms().or(context).unwrap_or(0)
}

/// The turn a place is in, and when that began.
fn turn_of(at: &str) -> &str {
    at.match_indices('-').nth(1).map_or(at, |(i, _)| &at[..i])
}

fn turn_ms(at: &str) -> u64 {
    let ms = at.split('-').next().and_then(|ms| ms.parse().ok());
    ms.unwrap_or(0)
}

/// Places sort as text: `<when the turn began>-<turn>-<how far into it>-<message>!`. A tool's
/// result has its call's place with `~<message>!` after it, so nothing ever comes between them:
/// `!` sorts before, and `~` after, all that a key is made of.
fn place(before: Option<&str>, own: &mut String, message: &Message) -> String {
    let key = message.key.as_str();
    if let Some(before) = before {
        if is_result(message) {
            return format!("{before}~{key}!");
        }
        if !begins(message) && turn_of(before) == *own {
            let n = before.split('-').nth(2).and_then(|n| n.parse::<u64>().ok());
            return format!("{own}-{:06}-{key}!", n.unwrap_or(0) + 1);
        }
    }
    let after = before.map_or(0, |b| turn_ms(b).saturating_add(1));
    *own = format!("{:013}-{key}", began(message).max(after));
    format!("{own}-000000-{key}!")
}

/// `messages`, each with a key. One saved by a build that gave none gets it from what it says,
/// its turn and how far into that it is: every copy of the history gives it the same one, also
/// when some have dropped the oldest turns.
pub(crate) fn keyed(messages: &[Message]) -> Vec<Message> {
    let mut out = messages.to_vec();
    if out.iter().any(|m| m.key.is_empty()) {
        let mut used = HashMap::new();
        let (mut turn, mut n) = (String::new(), 0);
        let mut given = Vec::new();
        for message in &out {
            let said = content_hash(message);
            if begins(message) {
                (turn, n) = (said.clone(), 0);
            }
            given.push(hash(&[&turn, &format!("{n}"), &said]));
            n += 1;
        }
        // The same more than once: counted from the end, since the oldest go first.
        let unkeyed = out.iter_mut().zip(given).filter(|(m, _)| m.key.is_empty());
        for (message, key) in unkeyed.rev() {
            message.key = another(&mut used, &key).into();
        }
    }
    // A message put in twice is two.
    let mut seen: BTreeSet<String> = out.iter().map(|m| m.key.as_str().into()).collect();
    let mut met = BTreeSet::new();
    for message in &mut out {
        let mut key = message.key.as_str().to_string();
        if met.contains(&key) {
            let first = key;
            let mut n = 2;
            key = format!("{first}.{n}");
            while seen.contains(&key) {
                n += 1;
                key = format!("{first}.{n}");
            }
            seen.insert(key.clone());
            message.key = key.clone().into();
        }
        met.insert(key);
    }
    out
}

/// `key`, told apart from the times it was `used` before.
fn another(used: &mut HashMap<String, usize>, key: &str) -> String {
    let n = used.entry(key.to_string()).or_default();
    *n += 1;
    if *n == 1 {
        key.to_string()
    } else {
        format!("{key}.{n}")
    }
}

/// Whether `theirs` is the later word on a message's content: changed more often, else longer,
/// else by hash, which only has to be the same choice everywhere.
fn content_later(mine: &Entry, theirs: &Entry) -> bool {
    let rank = |e: &Entry| (e.row.edits, e.message.content.len(), e.row.hash.clone());
    rank(theirs) > rank(mine)
}

fn mark_later(mine: &Entry, theirs: &Entry) -> bool {
    let rank = |e: &Entry| (e.row.marks, e.message.removed.clone());
    rank(theirs) > rank(mine)
}

impl Row {
    fn new(at: String, life: u64, message: &Message) -> Self {
        Self {
            key: message.key.as_str().to_string(),
            at,
            life,
            edits: 0,
            marks: 0,
            hash: content_hash(message),
            since: 0,
            touched: 0,
        }
    }
}

impl Places {
    fn entries(&mut self, messages: &[Message]) -> BTreeMap<String, Entry> {
        let rows = std::mem::take(&mut self.rows).into_iter();
        rows.zip(messages)
            .map(|(row, message)| (row.key.clone(), row, message.clone()))
            .map(|(key, row, message)| (key, Entry { row, message }))
            .collect()
    }

    fn drop_message(&mut self, entry: &Entry, upto: &BTreeMap<String, String>, now: u64) {
        let row = &entry.row;
        let gone = Gone {
            at: row.at.clone(),
            life: row.life.saturating_add(1),
            upto: upto.get(turn_of(&row.at)).unwrap_or(&row.at).clone(),
            dropped_ms: now,
        };
        self.gone.insert(row.key.clone(), gone);
    }

    /// The places for a history stored without them, or changed since by a build that keeps
    /// none. That one drops the keys too; `self` says what they were.
    pub(crate) fn catch_up(mut self, messages: &[Message], generation: u64) -> Kept {
        let known = std::mem::take(&mut self.rows);
        let mut given = messages.to_vec();
        let mut next = 0;
        for message in given.iter_mut().filter(|m| m.key.is_empty()) {
            let hash = content_hash(message);
            if let Some(k) = (next..known.len()).find(|&k| known[k].hash == hash) {
                message.key = known[k].key.clone().into();
                next = k + 1;
            }
        }
        let given = keyed(&given);
        let mut known: HashMap<String, Row> =
            known.into_iter().map(|r| (r.key.clone(), r)).collect();
        let mut live = BTreeMap::new();
        let mut last: Option<String> = None;
        for message in given {
            let key = message.key.as_str().to_string();
            let mut row = known.remove(&key).unwrap_or_else(|| {
                let at = place(last.as_deref(), &mut self.own, &message);
                let life = self
                    .gone
                    .remove(&key)
                    .map_or(1, |g| g.life.saturating_add(1));
                Row::new(at, life, &message)
            });
            row.hash = content_hash(&message);
            last = Some(row.at.clone());
            live.insert(key, Entry { row, message });
        }
        let upto = last_places(known.values().chain(live.values().map(|e| &e.row)));
        let now = latest(&live);
        for row in known.into_values() {
            let message = Message::user(Vec::new());
            self.drop_message(&Entry { row, message }, &upto, now);
        }
        (self.generation, self.saved) = (generation, generation);
        // What was held back stays so: whoever reads this history isn't shown it, so a save must
        // not take it for dropped.
        let held = std::mem::take(&mut self.held);
        let mut kept = self.settle(live, HashMap::new(), None);
        kept.places.held = held;
        kept.places.digest = kept.places.digest_with_held(&kept.messages);
        kept
    }

    /// Adds what was held back, as news from `generation`: no writer has seen it.
    fn release(&mut self, live: &mut BTreeMap<String, Entry>, generation: u64) {
        for mut entry in std::mem::take(&mut self.held) {
            entry.row.since = generation;
            live.insert(entry.row.key.clone(), entry);
        }
    }

    /// The history `mine` with what was held back, or `None` when nothing was.
    pub(crate) fn unheld(mut self, mine: &[Message]) -> Option<Kept> {
        if self.held.is_empty() {
            return None;
        }
        self.generation += 1;
        let mut live = self.entries(mine);
        self.release(&mut live, self.generation);
        Some(self.settle(live, HashMap::new(), None))
    }

    /// What `new` makes of the stored history `old`, whose places these are. The writer last saw
    /// generation `seen`: what came from another copy after that is news to it, and stays. A
    /// step that a turn saved and then took back may return: see [`Self::settle`].
    pub(crate) fn save(mut self, old: &[Message], new: &[Message], seen: u64) -> Kept {
        // What the writer still doesn't know after this gets the generation after the one it is
        // told, so its next save doesn't undo that either.
        self.saved = self.generation + 1;
        self.generation += 2;
        let stamp = self.generation;
        let mut stored = self.entries(old);
        self.release(&mut stored, stamp);
        let upto = last_places(stored.values().map(|e| &e.row).filter(|r| r.since <= seen));
        let mut live = BTreeMap::new();
        let mut spare = HashMap::new();
        let mut last: Option<String> = None;
        for message in keyed(new) {
            let key = message.key.as_str().to_string();
            if let Some(mut entry) = stored.remove(&key) {
                let news = entry.row.touched > seen;
                let was = &entry.message;
                if was.content != message.content {
                    // Beside another copy's change, guidance added here still counts.
                    if !news || message.content.starts_with(&was.content) {
                        entry.message.content = message.content;
                        entry.row.hash = content_hash(&entry.message);
                        entry.row.edits += 1;
                    } else {
                        entry.row.touched = stamp;
                    }
                }
                if entry.message.removed != message.removed {
                    if !news || entry.message.removed.is_none() {
                        entry.message.removed = message.removed;
                        entry.row.marks += 1;
                    } else {
                        entry.row.touched = stamp;
                    }
                }
                entry.row.since = 0;
                last = Some(entry.row.at.clone());
                live.insert(key, entry);
            } else if let Some(gone) = self.gone.get(&key) {
                // Another copy dropped it, and the writer has it still.
                last = Some(gone.at.clone());
                spare.insert(key, message);
            } else {
                let at = place(last.as_deref(), &mut self.own, &message);
                last = Some(at.clone());
                let row = Row::new(at, 1, &message);
                live.insert(key, Entry { row, message });
            }
        }
        let had: BTreeSet<String> = live.keys().chain(spare.keys()).cloned().collect();
        let now = latest(&live);
        for (key, mut entry) in stored {
            if entry.row.since <= seen {
                self.drop_message(&entry, &upto, now);
                spare.insert(key, entry.message);
            } else {
                entry.row.since = stamp;
                live.insert(key, entry);
            }
        }
        let end = last.filter(|_| new.last().is_some_and(calls));
        let mut kept = self.settle(live, spare, end);
        let places = &mut kept.places;
        for row in places.rows.iter_mut().filter(|r| had.contains(&r.key)) {
            row.since = 0;
        }
        let news = |r: &Row| r.since == stamp || r.touched == stamp;
        if places.held.is_empty() && !places.rows.iter().any(news) {
            places.generation = places.saved;
        }
        kept
    }

    /// The stored history `mine` with all that `theirs` adds, or `None` when that is nothing.
    /// `asking` says an approval is open in this conversation.
    pub(crate) fn join(
        &self,
        mine: &[Message],
        theirs: &SharedHistory,
        asking: bool,
    ) -> Option<Kept> {
        let mut out = self.clone();
        out.generation += 1;
        let stamp = out.generation;
        let end = (mine.last().is_some_and(calls) && asking)
            .then(|| self.rows.last().map(|r| r.at.clone()))
            .flatten();
        let mut live = out.entries(mine);
        out.release(&mut live, stamp);
        let mut spare = HashMap::new();
        for (key, gone) in &theirs.gone {
            if let Some(had) = live.get(key) {
                if had.row.life > gone.life {
                    continue;
                }
                spare.extend(live.remove(key).map(|had| (key.clone(), had.message)));
            }
            let rank = |g: &Gone| {
                let upto = std::cmp::Reverse(g.upto.clone());
                (g.life, g.at.clone(), upto, g.dropped_ms)
            };
            match out.gone.get(key) {
                Some(have) if rank(have) >= rank(gone) => {}
                _ => {
                    out.gone.insert(key.clone(), gone.clone());
                }
            }
        }
        for entry in &theirs.messages {
            let key = &entry.row.key;
            if out.gone.get(key).is_some_and(|g| g.life > entry.row.life) {
                spare.insert(key.clone(), entry.message.clone());
                continue;
            }
            out.gone.remove(key);
            let Some(have) = live.get_mut(key) else {
                let mut entry = entry.clone();
                (entry.row.since, entry.row.touched) = (stamp, stamp);
                live.insert(key.clone(), entry);
                continue;
            };
            if content_later(have, entry) {
                have.message.content.clone_from(&entry.message.content);
                have.row.hash.clone_from(&entry.row.hash);
                have.row.touched = stamp;
            }
            if mark_later(have, entry) {
                have.message.removed.clone_from(&entry.message.removed);
                have.row.touched = stamp;
            }
            let (row, their) = (&mut have.row, &entry.row);
            row.edits = row.edits.max(their.edits);
            row.marks = row.marks.max(their.marks);
            row.life = row.life.max(their.life);
            if their.at > row.at {
                row.at.clone_from(&their.at);
            }
        }
        let joined = out.settle(live, spare, end);
        (joined.places.digest != self.digest || joined.places.held.len() != self.held.len())
            .then_some(joined)
    }

    /// Puts it all in order. `spare` has what dropped messages say, where that is at hand, and
    /// `end` is the place of a call nothing may come after yet.
    fn settle(
        mut self,
        mut live: BTreeMap<String, Entry>,
        mut spare: HashMap<String, Message>,
        end: Option<String>,
    ) -> Kept {
        // A turn that went on after another copy dropped it comes back whole.
        let reach = last_places(live.values().map(|e| &e.row));
        let back = self.gone.iter().filter(|(key, gone)| {
            let reach = reach.get(turn_of(&gone.at));
            spare.contains_key(*key) && reach.is_some_and(|r| *r > gone.upto)
        });
        let back: Vec<String> = back.map(|(key, _)| key.clone()).collect();
        for key in back {
            let (Some(gone), Some(message)) = (self.gone.remove(&key), spare.remove(&key)) else {
                continue;
            };
            let mut row = Row::new(gone.at, gone.life.saturating_add(1), &message);
            row.since = self.generation;
            live.insert(key, Entry { row, message });
        }
        let now = latest(&live);
        self.gone
            .retain(|_, gone| gone.dropped_ms.saturating_add(REMEMBERED_MS) > now);
        let mut all: Vec<Entry> = live.into_values().collect();
        all.sort_by(|a, b| a.row.at.cmp(&b.row.at));
        self.digest = self.digest_of(&all);
        if let Some(end) = end {
            let after = all.partition_point(|e| e.row.at <= end);
            self.held = all.split_off(after);
        }
        let messages;
        (self.rows, messages) = all.into_iter().map(|e| (e.row, e.message)).unzip();
        Kept {
            messages,
            places: self,
        }
    }

    /// A call the turn under way here hasn't got a result for: that turn's own business.
    fn private(&self, all: &[Entry], i: usize) -> bool {
        let at = &all[i].row.at;
        let answered = |e: &Entry| e.row.at.starts_with(&format!("{at}~"));
        calls(&all[i].message) && turn_of(at) == self.own && !all.get(i + 1).is_some_and(answered)
    }

    fn digest_of(&self, all: &[Entry]) -> String {
        let mut said = String::new();
        for (i, Entry { row, message }) in all.iter().enumerate() {
            if !self.private(all, i) {
                let (at, life, hash) = (&row.at, row.life, &row.hash);
                let removed = message.removed.as_deref().unwrap_or_default();
                said += &format!("{at} {life} {} {hash} {} {removed}\n", row.edits, row.marks);
            }
        }
        for (key, g) in &self.gone {
            said += &format!("{key} {} {} {} {}\n", g.at, g.life, g.upto, g.dropped_ms);
        }
        hash(&[&said])
    }

    /// The history with what is held back from it, in order.
    fn all(&mut self, messages: &[Message]) -> Vec<Entry> {
        let mut all: Vec<Entry> = self.entries(messages).into_values().collect();
        all.append(&mut self.held);
        all.sort_by(|a, b| a.row.at.cmp(&b.row.at));
        all
    }

    fn digest_with_held(&self, messages: &[Message]) -> String {
        let all = self.clone().all(messages);
        self.digest_of(&all)
    }

    pub(crate) fn share(mut self, session: &str, messages: &[Message]) -> SharedHistory {
        let all = self.all(messages);
        let private: BTreeSet<usize> = (0..all.len()).filter(|&i| self.private(&all, i)).collect();
        let shared = all.into_iter().enumerate();
        let shared = shared.filter(|(i, _)| !private.contains(i));
        SharedHistory {
            session: session.into(),
            messages: shared.map(|(_, e)| e).collect(),
            gone: self.gone,
        }
    }
}

/// The last place in each turn.
fn last_places<'a>(rows: impl Iterator<Item = &'a Row>) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for row in rows {
        let last = out.entry(turn_of(&row.at).to_string()).or_default();
        if row.at > *last {
            last.clone_from(&row.at);
        }
    }
    out
}

/// When the latest turn began.
fn latest(live: &BTreeMap<String, Entry>) -> u64 {
    live.values()
        .map(|e| turn_ms(&e.row.at))
        .max()
        .unwrap_or_default()
}
