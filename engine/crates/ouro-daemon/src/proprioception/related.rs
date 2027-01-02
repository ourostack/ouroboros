//! What the agent's own desk already says about what it is working on: the open card that fits
//! best and a person's words on it, in front of a turn before it answers or briefs anyone.
//!
//! Agreeing to look first doesn't make an agent look, so the turn looks for it: when it starts, by
//! the message and the exchange before it, and before each later step, by the guidance that came
//! and what the agent just did. It is information in the turn; no send waits for it.
//!
//! The cards on a Family agent's board ([`super::peer_board`]) are looked through the same way.
//!
//! A chat that has worked with a card also hears when another session changes its plan or closes
//! it, so a person isn't left with a plan that was dropped.

use crate::nerves::opening::{OPENING_TOKENS_LIMIT, context_tokens};
use crate::proprioception::go;
use crate::proprioception::lessons;
use crate::proprioception::now_board::View;
use crate::proprioception::peer_board::{Row, boards, is_agent};
use crate::proprioception::shown::Shown;
use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{ContentBlock, Message, Role, Trust};
use ouro_mind::bundle::DeskRoots;
use ouro_mind::now::NEWS_PREFIX;
use ouro_mind::now::ago;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// Words that more than one card in this many uses say nothing about which card is meant.
const COMMON: usize = 4;
/// How many of a person's lines a card shows, newest first.
pub(super) const RULINGS: usize = 4;
/// How many messages before this one the lookup reads, at half weight.
const EXCHANGE: usize = 4;

/// How well a card's best passage must fit the topic to be shown. Chosen by this lane's agent on
/// 2026-12-22 from 2,890 lookups in real chats, scored by the cards each went on to name and a
/// sample read by eye: lower, most cards were beside the point; here about half were on it. Fairly
/// sure; it only decides what is shown.
const PASSAGE: f64 = 0.45;

/// What comes before the cards of the agent's own that a chat has worked with.
const HERE: &str = "cards named in this chat, as they read now (each next step's first sentence; its \
                    task.md has the rest); if you told anyone something else, tell them:";

/// What comes before the ids of the cards that had no room, the agent's own and a peer's.
const MORE_HERE: &str = "changed too; before you go by what this chat says of one, or if you told \
                         anyone about it, read its desk/<id>/task.md";
const MORE_THERE: &str = "more on it, which your next turns here show";

/// The most tokens that the open card and the cards named in a chat take in a turn together.
/// 740: Ari 2026-12-31: about 20k tokens before a person's first word; this is the cards' share;
/// guess. It was 600 while their text was counted as prose, and is the same length of text.
const CARD_TOKENS: f64 = 740.0;

/// What a turn's context leaves free of a turn's [`OPENING_TOKENS_LIMIT`], for what an estimate misses.
/// 300: Slugger 2027-01-01, "less 300 to spare"; guess
const SPARE_TOKENS: f64 = 300.0;

/// The estimated tokens a turn's context may take beside a `fixed` part, for a model that counts
/// `scale` for each estimated one.
pub(crate) fn context_room(fixed: f64, scale: f64) -> f64 {
    (OPENING_TOKENS_LIMIT as f64 - SPARE_TOKENS) / scale - fixed
}

/// The estimated tokens the cards may take in a turn whose opening has `others` estimated beside
/// them: what is left of the limit, up to [`CARD_TOKENS`] by the estimate and by the model's count,
/// which is `scale` for each estimated one.
pub(crate) fn cards_room(others: f64, scale: f64) -> f64 {
    context_room(others, scale).clamp(0.0, CARD_TOKENS / scale.max(1.0))
}

/// Once a step has this many lines about who said go, the other cards wait for the next one.
/// ouroboros#3804 chose it on 2027-01-02 so a chat that names many cards isn't flooded; a guess,
/// not measured.
const GOS: usize = 6;

/// How [`Desk::related`] names the card a turn is about.
const OPEN_CARD: &str = " open card ";

/// The card a session's saved `history` was about: the one its lookups found most often.
pub(super) fn about(history: &str) -> Option<&str> {
    let mut found: BTreeMap<&str, usize> = BTreeMap::new();
    for rest in history.split(OPEN_CARD).skip(1) {
        if let Some((id, _)) = rest.split_once(" (").filter(|(id, _)| id.contains('/')) {
            *found.entry(id).or_default() += 1;
        }
    }
    found.into_iter().max_by_key(|(_, n)| *n).map(|(id, _)| id)
}

/// What a card says of itself: its fields and its body.
pub(super) struct Page {
    front: String,
    pub(super) body: String,
}

struct Card {
    /// `your`, or `Ouroboros's` on a card from a peer's board.
    whose: String,
    /// `track/slug`.
    id: String,
    title: String,
    /// The words of its id and title.
    named: HashSet<String>,
    uses: HashMap<Arc<str>, usize>,
    length: usize,
    /// What the card says now, then its log from the newest line back.
    passages: Vec<Passage>,
}

#[derive(Default)]
struct Passage {
    text: String,
    /// The heading and first line of the log entry it is in, its date and condition among them.
    entry: Option<Arc<str>>,
    /// The heading alone, where `entry` quotes a person.
    date: Option<Arc<str>>,
    /// The card's file it is from. A peer's card has none here.
    file: &'static str,
    /// It is part of the card's current next step.
    next: bool,
    /// A list or table under it was left out.
    more: bool,
    /// Each word once, in order.
    words: Vec<Arc<str>>,
    /// The longest thing it quotes a person saying.
    said: Option<String>,
    /// It quotes a person, in however few words.
    quotes: bool,
    /// It is from the log, or from what a peer's board says people said: the newest comes first.
    dated: bool,
    /// It is among the last people said there, which may have changed what they said before.
    newest: bool,
}

impl Passage {
    fn uses(&self, word: &str) -> bool {
        self.words.binary_search_by(|w| (**w).cmp(word)).is_ok()
    }
}

/// The agent's open cards, read once for a turn.
pub(crate) struct Desk {
    index: Arc<Index>,
    pub(super) open: OpenCards,
    folders: Arc<Folders>,
    /// The peers' cards that are not on these desks, as they were when each last wrote.
    peers: Vec<Theirs>,
    /// Each peer's name and the lessons it keeps.
    pub(super) taught: Vec<(String, Vec<String>)>,
    pub(super) bundle_root: PathBuf,
    /// What of other chats this turn may be shown.
    shown: Shown,
    /// What this turn had no room for: news of cards it was given by id, and an excerpt's lines.
    named: Mutex<HashSet<String>>,
}

/// Every card's folder by its id, finished ones too.
type Folders = BTreeMap<String, PathBuf>;

/// The cards a lookup goes through.
#[derive(Default)]
struct Index {
    cards: Vec<Arc<Card>>,
    /// How many cards use each word.
    used_by: HashMap<Arc<str>, usize>,
}

impl Index {
    fn of(cards: Vec<Arc<Card>>) -> Self {
        let mut used_by = HashMap::new();
        for word in cards.iter().flat_map(|c| c.uses.keys()) {
            *used_by.entry(Arc::clone(word)).or_insert(0) += 1;
        }
        Self { cards, used_by }
    }

    fn holds(&self, cards: &[Arc<Card>]) -> bool {
        self.cards.len() == cards.len()
            && self.cards.iter().zip(cards).all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

/// A digest of everything a [`Card`] is made from.
type Source = [u8; 32];

fn source<'a>(parts: impl IntoIterator<Item = &'a str>) -> Source {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part);
    }
    digest.finalize().into()
}

/// The daemon's one copy of what its turns look through. A turn reads every card's files itself
/// and parses only the ones whose words are new, so it never gets an older card than the files
/// hold, and it never waits for another turn's reading. What it got stays as it was until it ends.
#[derive(Default)]
pub(crate) struct Shelf {
    readings: AtomicU64,
    held: Mutex<Held>,
    #[cfg(test)]
    pub(crate) parsed: AtomicU64,
}

#[derive(Default)]
struct Held {
    /// Every parsed card that `index` or a running turn still uses.
    cards: HashMap<Source, Weak<Card>>,
    /// Which reading `index` and `folders` are from.
    reading: u64,
    index: Arc<Index>,
    folders: Arc<Folders>,
}

impl Shelf {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Numbers a reading of the desk; call it before looking at any file.
    fn begin(&self) -> u64 {
        self.readings.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn card(&self, source: Source, parse: impl FnOnce() -> Card) -> Arc<Card> {
        let known = |held: &Held| held.cards.get(&source).and_then(Weak::upgrade);
        if let Some(card) = known(&self.held()) {
            return card;
        }
        #[cfg(test)]
        self.parsed.fetch_add(1, Ordering::Relaxed);
        let card = Arc::new(parse());
        let mut held = self.held();
        // Another turn may have parsed it meanwhile; keep one copy.
        known(&held).unwrap_or_else(|| {
            held.cards.insert(source, Arc::downgrade(&card));
            Arc::clone(&card)
        })
    }

    /// Ends `reading`, which found `cards` and `folders`, and gives back the shared copy of each.
    fn keep(
        &self,
        reading: u64,
        cards: Vec<Arc<Card>>,
        folders: Folders,
    ) -> (Arc<Index>, Arc<Folders>) {
        let now = Arc::clone(&self.held().index);
        let mut index = if now.holds(&cards) {
            now
        } else {
            Arc::new(Index::of(cards))
        };
        let mut folders = Arc::new(folders);
        let mut held = self.held();
        let (mut double, mut double_folders) = (None, None);
        if held.index.holds(&index.cards) {
            double = Some(std::mem::replace(&mut index, Arc::clone(&held.index)));
        }
        if held.folders == folders {
            double_folders = Some(std::mem::replace(&mut folders, Arc::clone(&held.folders)));
        }
        // A slow reading that began before the one held here doesn't replace it.
        let old = (held.reading < reading).then(|| {
            held.reading = reading;
            (
                std::mem::replace(&mut held.index, Arc::clone(&index)),
                std::mem::replace(&mut held.folders, Arc::clone(&folders)),
            )
        });
        held.cards.retain(|_, card| card.strong_count() > 0);
        drop(held);
        // Freeing a whole desk takes a while, so nobody waits on the lock for it.
        drop((old, double, double_folders));
        (index, folders)
    }
}

/// Only the agent's own cards, without peer boards, passages or logs.
#[derive(Default)]
pub(super) struct OpenCards {
    pub ids: BTreeSet<String>,
    /// Every card read, finished and paused ones too.
    pub known: Vec<String>,
    pub partial: bool,
}

/// A card on a peer's board.
struct Theirs {
    who: String,
    /// How old its board is and when it last wrote.
    age: String,
    /// The peer is who this chat is with, so its whole board is shown here.
    here: bool,
    row: Row,
}

/// What [`Desk::cards`] puts in front of a turn.
pub(crate) struct Cards {
    /// The open card the turn is about.
    pub related: Option<String>,
    /// The cards named in this chat that changed.
    pub changed: Option<String>,
}

impl Cards {
    fn tokens(&self) -> f64 {
        let both = self.related.iter().chain(&self.changed);
        context_tokens(both.map(String::len).sum())
    }
}

/// What the open card says about a turn's topic.
struct Excerpt {
    head: String,
    lines: Vec<Line>,
    /// The files of what people said past the first [`RULINGS`].
    past: Vec<Option<String>>,
    /// The card, when its next step quotes a person.
    step: Option<String>,
}

struct Line {
    rank: Rank,
    /// It has words of what the turn is about.
    fits: bool,
    start: String,
    /// What comes under `start`.
    under: Option<String>,
    /// It quotes a person.
    quotes: bool,
    /// What `start` is without the person's words that are in it beside this line's own.
    date: Option<String>,
    /// The file it is from, unless a peer has it.
    file: Option<String>,
    shown: bool,
}

impl Line {
    fn text(&self) -> String {
        format!(
            "{}\n{}",
            self.start,
            self.under.as_deref().unwrap_or_default()
        )
    }
}

/// Which of an open card's lines get room first.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Rank {
    Newest,
    /// A person said it, and it fits the topic.
    Said,
    Next,
    Rest,
}

impl Excerpt {
    fn render(&self) -> Option<String> {
        // Each line that starts something, with what comes under it.
        let mut parts: Vec<(&str, Vec<&str>)> = Vec::new();
        for line in self.lines.iter().filter(|l| l.shown) {
            let under = line.under.as_deref();
            match parts.iter_mut().find(|(known, _)| *known == line.start) {
                Some((_, lines)) => lines.extend(under),
                None => parts.push((&line.start, under.into_iter().collect())),
            }
        }
        let mut text = self.head.clone();
        for (start, under) in parts {
            text += &format!("\n- {start}");
            text.extend(under.iter().map(|line| format!("\n  - {line}")));
        }
        let left = self.lines.iter().filter(|l| !l.shown).map(|l| &l.file);
        let left: Vec<&Option<String>> = left.chain(&self.past).collect();
        if !left.is_empty() {
            let files: BTreeSet<&str> = left.iter().filter_map(|f| f.as_deref()).collect();
            let files = files.into_iter().collect::<Vec<_>>().join(" and ");
            let read = match files.as_str() {
                "" => "its owner can tell you".to_string(),
                files => format!("read {files}"),
            };
            text += &format!("\n- [cut; {} more on this: {read}]", left.len());
        }
        (!self.lines.is_empty()).then_some(text)
    }
}

/// A card named in this chat whose plan reads differently from what the chat holds.
struct Change {
    heading: String,
    /// It is on the agent's own desk.
    own: bool,
    /// Where the chat last named it.
    at: Option<usize>,
    id: String,
    /// How its line starts, and the part that is news.
    start: String,
    news: String,
    shown: bool,
}

impl Change {
    fn key(&self) -> String {
        format!("{}\n{}", self.id, self.news)
    }
}

/// What a lookup is about: each word, and how much it counts. Ordered, so that sums over it come
/// out the same every time.
#[derive(Default)]
pub(crate) struct Topic(BTreeMap<String, f64>);

impl Topic {
    fn add(&mut self, weight: f64, text: &str) {
        for word in split(text) {
            let counts = self.0.entry(word).or_default();
            *counts = counts.max(weight);
        }
    }

    /// The message a turn starts with, after `history`.
    pub(crate) fn opening(message: &Message, history: &[Message]) -> Self {
        let mut topic = Self::default();
        topic.add(1.0, &spoken(message));
        let before = history.iter().rev().map(spoken);
        for text in before.filter(|t| !t.trim().is_empty()).take(EXCHANGE) {
            topic.add(0.5, &text);
        }
        topic
    }

    /// What the turn that `history` ends in just did, and the guidance that came meanwhile.
    pub(crate) fn step(history: &[Message]) -> Self {
        let mut topic = Self::default();
        let done = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
        if !history.last().is_some_and(|m| m.content.iter().any(done)) {
            // The turn has done nothing yet, and it opened with its own lookup.
            return topic;
        }
        for message in history.iter().rev().take(2) {
            if message.role == Role::User {
                topic.add(1.0, &spoken(message));
                continue;
            }
            for block in &message.content {
                if let ContentBlock::ToolUse { input, .. } = block {
                    topic.add(1.0, &input.to_string());
                }
            }
        }
        topic
    }
}

/// What someone said in `message`: its text and the messages it sent, without the harness's own.
fn spoken(message: &Message) -> String {
    let said = message.content.iter().filter_map(|block| match block {
        ContentBlock::Text { text, .. } => {
            let harness = text.starts_with("<turn_context")
                || text.starts_with("[harness")
                || ouro_core::waiting::is_line(text);
            (!harness).then_some(text.as_str())
        }
        ContentBlock::ToolUse { name, input, .. } if name == "send_message" => {
            input["text"].as_str()
        }
        _ => None,
    });
    said.collect::<Vec<_>>().join("\n")
}

pub(super) fn split(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
}

/// The first names of the people in Family, whose quoted words count.
pub(super) fn people(friends: &[FriendRecord]) -> Vec<String> {
    friends
        .iter()
        .filter(|f| f.trust_level == Trust::Family && !is_agent(f))
        .filter_map(|f| f.name.split_whitespace().next().map(str::to_string))
        .collect()
}

/// Every card on the bundle's desks, by `track/slug`.
pub(super) fn cards_in(bundle_root: &Path) -> BTreeMap<String, PathBuf> {
    let mut folders = BTreeMap::new();
    visit_folders(bundle_root, |id, dir| {
        folders.insert(id, dir);
    });
    folders
}

/// Visit candidates in desk order, returning whether the listing was incomplete.
fn visit_folders(bundle_root: &Path, mut visit: impl FnMut(String, PathBuf)) -> bool {
    let DeskRoots { roots, mut partial } = DeskRoots::read(bundle_root);
    let mut dirs = |dir: &Path, optional: bool| {
        let mut found = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                partial |= !optional || e.kind() != io::ErrorKind::NotFound;
                return found;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                partial = true;
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(['_', '.']) {
                continue;
            }
            let is_dir = entry.file_type().and_then(|kind| {
                if kind.is_symlink() {
                    std::fs::metadata(entry.path()).map(|m| m.is_dir())
                } else {
                    Ok(kind.is_dir())
                }
            });
            match is_dir {
                Ok(true) => found.push((name, entry.path())),
                Ok(false) => {}
                Err(_) => partial = true,
            }
        }
        found
    };
    for (name, root) in roots {
        for (track, path) in dirs(&root, name.is_none()) {
            for (slug, dir) in dirs(&path, false) {
                visit(format!("{track}/{slug}"), dir);
            }
        }
    }
    partial
}

impl OpenCards {
    /// Share the turn's one read of each task.md with the topic lookup. A habit that only
    /// needs the board doesn't have to build the search index.
    pub(super) fn read(
        root: &Path,
        mut visit: impl FnMut(&str, &Path, &Page),
    ) -> (Self, BTreeMap<String, PathBuf>) {
        let mut open = Self::default();
        let mut folders = BTreeMap::new();
        let partial = visit_folders(root, |id, dir| {
            // The first readable card owns this id, even if closed.
            let std::collections::btree_map::Entry::Vacant(entry) = folders.entry(id) else {
                return;
            };
            let raw = match std::fs::read_to_string(dir.join("task.md")) {
                Ok(raw) => raw,
                // A track may have ordinary folders alongside its cards.
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => {
                    open.partial = true;
                    return;
                }
            };
            let entry = entry.insert_entry(dir);
            let Some(page) = Page::parse(&raw) else {
                open.partial = true;
                return;
            };
            let id = entry.key();
            match page.field("status").as_deref() {
                Some(status) if closed(status) => return,
                Some("paused") => {}
                None | Some("") => open.partial = true,
                Some(_) => {
                    open.ids.insert(id.clone());
                }
            }
            visit(id, entry.get(), &page);
        });
        open.partial |= partial;
        open.known = folders.keys().cloned().collect();
        (open, folders)
    }
}

/// The longest thing `line` quotes one of `people` saying, of `least` words or more: their name,
/// then, in the same sentence, their words in quotation marks.
fn quote(line: &str, people: &[String], least: usize) -> Option<String> {
    let mut sentences = Vec::new();
    let mut named = false;
    // Every second piece is inside quotation marks.
    for (i, piece) in line.split(QUOTES).enumerate() {
        if i % 2 == 1 {
            if named {
                sentences.push(piece);
            }
            continue;
        }
        let ends = piece.rfind(". ").map(|at| at + 2);
        let last = &piece[ends.unwrap_or(0)..];
        named = (named && ends.is_none())
            || last
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| people.iter().any(|name| name == w));
    }
    sentences
        .into_iter()
        .filter(|said| said.split_whitespace().count() >= least)
        .max_by_key(|said| said.len())
        .map(str::to_string)
}

impl Page {
    pub(super) fn read(dir: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(dir.join("task.md")).ok()?;
        Self::parse(&raw)
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let rest = raw
            .strip_prefix("---\n")
            .or_else(|| raw.strip_prefix("---\r\n"))?;
        let mut consumed = 0;
        for line in rest.split_inclusive('\n') {
            if matches!(line, "---\n" | "---\r\n") {
                return Some(Self {
                    front: rest[..consumed].to_string(),
                    body: rest[consumed + line.len()..].to_string(),
                });
            }
            consumed += line.len();
        }
        None
    }

    /// The field `name` as its author wrote it: YAML may fold it over indented lines and quote it.
    pub(super) fn field(&self, name: &str) -> Option<String> {
        let mut lines = self.front.lines();
        let first = lines.find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
        let folded = first.trim_start().starts_with(['>', '|']);
        let first = if folded { "" } else { first };
        let rest = lines.take_while(|l| l.starts_with([' ', '\t']));
        let words = [first].into_iter().chain(rest);
        let words = words.flat_map(str::split_whitespace).collect::<Vec<_>>();
        let value = words.join(" ");
        let inside = |q: char| value.strip_prefix(q)?.strip_suffix(q);
        Some(match (folded, inside('\''), inside('"')) {
            (false, Some(said), _) => said.replace("''", "'"),
            (false, _, Some(said)) => said.replace("\\\"", "\""),
            _ => value,
        })
    }

    /// `done` or `cancelled`, once it is.
    fn closed(&self) -> Option<String> {
        self.field("status").filter(|s| closed(s))
    }

    /// What it says after [`NEXT_STEP`], and whether [`step`] left more under it.
    pub(super) fn next_step(&self) -> Option<(String, bool)> {
        let (_, rest) = self.body.split_once(NEXT_STEP)?;
        let lines: Vec<&str> = rest.lines().collect();
        let (said, more, _) = step(&lines);
        let next = said.join("\n").trim().to_string();
        (!next.is_empty()).then_some((next, more))
    }
}

const NEXT_STEP: &str = "**Next step:**";

/// Ends a peer's next step that has more under it.
pub(super) const MORE: &str = " … [more under it on the card]";

/// What the list item `line` says, if it is one. In the middle of a paragraph only a list's first number starts
/// one: any other is a wrapped line that starts with a number.
fn item(line: &str, in_list: bool) -> Option<&str> {
    let after = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let marks: &[char] = match &line[..line.len() - after.len()] {
        "" => &['-', '*', '+'],
        "1" => &['.', ')'],
        number if in_list && number.len() < 4 => &['.', ')'],
        _ => return None,
    };
    after.strip_prefix(marks)?.strip_prefix(' ')
}

fn introduces(said: &str) -> bool {
    said.trim_end_matches(['*', '_', ' ']).ends_with(':')
}

/// The next step that starts `lines`, whether a list or table under it was left out, and how many
/// lines it took. Such a list is often what was done so far, unless the step introduces it or is
/// the list: then its open items are the step, and ticked ones count as left out.
pub(crate) fn step<'a>(lines: &[&'a str]) -> (Vec<&'a str>, bool, usize) {
    let mut said: Vec<&str> = Vec::new();
    let (mut list, mut ticked, mut more) = (false, false, false);
    for (at, line) in lines.iter().enumerate() {
        let line = line.trim();
        let ours = list || said.iter().all(|l| l.is_empty()) || introduces(said[said.len() - 1]);
        if let Some(says) = item(line, ours) {
            if !ours {
                return (said, true, at);
            }
            list = true;
            ticked = says.trim_start().starts_with("[x]") || says.trim_start().starts_with("[X]");
            more |= ticked;
        } else if at > 0 {
            let heading = line.starts_with('#') && line.trim_start_matches('#').starts_with(' ');
            if line.is_empty() || heading || line.starts_with('|') {
                return (said, more || line.starts_with('|'), at);
            }
        }
        if !ticked {
            said.push(line);
        }
    }
    (said, more, lines.len())
}

pub(super) const QUOTES: [char; 3] = ['"', '\u{201c}', '\u{201d}'];

/// The sentences and list items of `text`, each of which says something: `1.` or `e.g.` alone
/// doesn't. What is quoted stays in one piece, and so does a list with what introduces it: they
/// can be conditions.
fn sentences(text: &str) -> Vec<&str> {
    let mut all = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (at, c) in text.char_indices() {
        if QUOTES.contains(&c) {
            quoted = !quoted && text[at + c.len_utf8()..].contains(QUOTES);
        } else if c.is_whitespace() && !quoted {
            let said = &text[start..at];
            let end = said.trim_end_matches(|c| QUOTES.contains(&c) || ")]*_`".contains(c));
            let number = said.split_whitespace().last().is_some_and(|word| {
                let digits = word.trim_end_matches('.');
                digits.len() < 4 && digits.chars().all(|c| c.is_ascii_digit())
            });
            let sentence =
                end.ends_with(['.', '!', '?']) && !number && said.split_whitespace().count() > 3;
            let listed = c == '\n' && item(&text[at + 1..], true).is_some();
            let titled = said.ends_with(NEXT_STEP);
            if listed && !titled && introduces(said) {
                break;
            }
            if sentence || (listed && !titled) {
                all.push(said.trim());
                start = at;
            }
        }
    }
    let last = text[start..].trim();
    all.extend((!last.is_empty()).then_some(last));
    all
}

fn first_sentence(text: &str) -> &str {
    sentences(text).first().copied().unwrap_or(text)
}

/// Whether what `text` quotes can be told from the rest of it: its marks pair up, and none is of a
/// kind that `sentences` would cut through.
fn quotes_read(text: &str) -> bool {
    let count = |mark: char| text.matches(mark).count();
    let odd = |mark: &str| text.contains(mark);
    let single = text.split_whitespace().any(|word| {
        let word = word.trim_start_matches(['(', '[', '*', '_']);
        word.starts_with(['\'', '\u{2018}'])
    });
    count('"').is_multiple_of(2)
        && count('\u{201c}') == count('\u{201d}')
        && !(single || odd("\u{201e}") || odd("\u{ab}"))
}

/// The first two sentences of `text`, and each one that quotes somebody with the one before it,
/// which may say who. Then that `file` has the rest, or the `more` that is under it.
/// Two: Slugger 2027-01-01, "at most its first couple of sentences".
fn brief(text: &str, file: &str, more: bool) -> String {
    let all = sentences(text);
    let quotes = |s: Option<&&str>| s.is_some_and(|s| s.contains(QUOTES));
    let mut kept: Vec<&str> = Vec::new();
    for (i, sentence) in all.iter().enumerate() {
        if i < 2 || quotes(Some(sentence)) || quotes(all.get(i + 1)) {
            kept.push(sentence);
        } else if kept.last() != Some(&"…") {
            kept.push("…");
        }
    }
    let short = format!("{} [cut; {file} has the rest]", kept.join(" "));
    if kept.contains(&"…") && short.len() < text.len() && quotes_read(text) {
        short
    } else if more {
        format!("{text} … [more under it in {file}]")
    } else {
        text.to_string()
    }
}

/// The lines of a card or log outside its code blocks, which hold words to use, not words that
/// are true. A block nobody closed is ordinary text.
fn prose(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    // Only a Markdown parser tells a block indented by four spaces from a list item's own text.
    let blocks = Parser::new(text).into_offset_iter();
    let mut indented = blocks
        .filter(|(event, _)| matches!(event, Event::Start(Tag::CodeBlock(CodeBlockKind::Indented))))
        .map(|(_, block)| block)
        .peekable();
    let ends = text.split_inclusive('\n').scan(0, |end, line| {
        *end += line.len();
        Some(*end)
    });
    let ends: Vec<usize> = ends.collect();
    let fence = |line: &str| {
        let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let long = line.chars().take_while(|c| *c == mark).count();
        // A line like ```this``` is code inside a sentence.
        let rest = &line[long..];
        (long > 2 && !rest.contains('`')).then_some((mark, long, rest.is_empty()))
    };
    let mut prose = Vec::new();
    let mut at = 0;
    while let Some(line) = lines.get(at) {
        // A block may open on a list item's own line, or be in a quote.
        let mark = |c: char| c.is_ascii_digit() || "-*+>.) ".contains(c);
        let end = fence(line.trim_start_matches(mark)).and_then(|(mark, long, _)| {
            lines[at + 1..].iter().position(|l| {
                fence(l.trim_start_matches(['>', ' ']))
                    .is_some_and(|(m, n, bare)| m == mark && n >= long && bare)
            })
        });
        match end {
            Some(inside) => at += inside + 2,
            None => {
                let start = at.checked_sub(1).map_or(0, |last| ends[last]);
                while indented.next_if(|block| block.end <= start).is_some() {}
                if indented.peek().is_none_or(|block| block.start >= ends[at]) {
                    prose.push(*line);
                }
                at += 1;
            }
        }
    }
    prose
}

fn closed(status: &str) -> bool {
    matches!(status, "done" | "cancelled")
}

#[cfg(test)]
std::thread_local! {
    pub(super) static PLAIN_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `text` as its bare words, so that a quote is found however it was wrapped or escaped.
pub(super) fn plain(text: &str) -> String {
    #[cfg(test)]
    PLAIN_BYTES.set(PLAIN_BYTES.get() + text.len());

    let mut out = String::with_capacity(text.len() + 2);
    out.push(' ');
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if !word.is_empty() {
            if word.is_ascii() {
                let start = out.len();
                out.push_str(word);
                out[start..].make_ascii_lowercase();
            } else {
                out.push_str(&word.to_lowercase());
            }
            out.push(' ');
        }
    }
    out
}

impl Card {
    fn own(id: &str, page: &Page, log: &str, people: &[String]) -> Self {
        let title = &page.field("title").unwrap_or_default();
        let mut passages: Vec<Passage> = Vec::new();
        let body = prose(&page.body);
        let mut at = 0;
        while let Some(line) = body.get(at) {
            at += 1;
            let mut passage = Passage {
                text: line.to_string(),
                file: "task.md",
                ..Passage::default()
            };
            // A next step is one thing to say, however it is wrapped.
            if let Some((before, said)) = line.split_once(NEXT_STEP) {
                let lines: Vec<&str> = [said].into_iter().chain(body[at..].to_vec()).collect();
                let (said, more, used) = step(&lines);
                let said = said.join("\n");
                let space = if said.starts_with('\n') { "" } else { " " };
                passage.text = format!("{before}{NEXT_STEP}{space}{said}");
                passage.next = true;
                passage.more = more;
                at += used - 1;
            }
            passages.push(passage);
        }
        let log = prose(log);
        let entries = log.chunk_by(|_, line| !line.starts_with("## "));
        passages.extend(entries.rev().flat_map(|lines| {
            let heading = lines[0].strip_prefix("## ").map(str::trim);
            let first = lines[1..].iter().find(|l| !l.is_empty());
            let entry: Option<Arc<str>> = heading.map(|heading| match first {
                Some(first) => format!("{heading}: {}", first.trim_start_matches("- ")).into(),
                None => heading.into(),
            });
            let quotes = entry.as_ref().filter(|e| quote(e, people, 1).is_some());
            let date = quotes.and(heading).and_then(|h| h.split(QUOTES).next());
            let date: Option<Arc<str>> = date.map(|date| date.trim().into());
            lines.iter().rev().map(move |line| Passage {
                text: line.trim_start_matches("## ").to_string(),
                entry: entry.clone(),
                date: date.clone(),
                file: "log.md",
                dated: true,
                ..Passage::default()
            })
        }));
        Self::of("your", id, title, passages, people)
    }

    /// A peer's card, by what its board says of it.
    fn theirs(theirs: &Theirs, people: &[String]) -> Self {
        let row = &theirs.row;
        let lines = [&row.next].into_iter().chain(&row.waiting);
        let lines = lines.map(|line| (line, false));
        let lines = lines.chain(row.said.iter().map(|line| (line, true)));
        let lines = lines.map(|(line, dated)| Passage {
            text: line.trim().to_string(),
            dated,
            ..Passage::default()
        });
        let whose = format!("{}'s", theirs.who);
        Self::of(&whose, &row.id, &row.title, lines.collect(), people)
    }

    fn of(
        whose: &str,
        id: &str,
        title: &str,
        mut passages: Vec<Passage>,
        people: &[String],
    ) -> Self {
        // The last [`RULINGS`] of the log, from the newest back. Two words in quotes are seldom an
        // instruction, but one may be "stop": those between count beside them.
        let mut heard: Vec<String> = Vec::new();
        let mut left = RULINGS;
        for p in &mut passages {
            let recent = p.dated && left > 0;
            p.said = quote(&p.text, people, 1);
            p.quotes = p.said.is_some();
            if !recent {
                p.said = quote(&p.text, people, 3);
            }
            if let Some(said) = p.said.as_ref().filter(|_| recent)
                && !heard.contains(said)
            {
                p.newest = true;
                left -= usize::from(said.split_whitespace().count() > 2);
                heard.push(said.clone());
            }
        }
        passages.retain(|p| p.newest || p.text.split_whitespace().count() > 3);
        // The card's passages share one copy of each word.
        let mut uses: HashMap<Arc<str>, usize> = HashMap::new();
        for p in &mut passages {
            for word in split(&p.text) {
                let word = match uses.get_key_value(word.as_str()) {
                    Some((known, _)) => Arc::clone(known),
                    None => word.into(),
                };
                p.words.push(Arc::clone(&word));
                *uses.entry(word).or_insert(0) += 1;
            }
            p.words.sort_unstable();
            p.words.dedup();
            p.words.shrink_to_fit();
        }
        Self {
            named: split(&format!("{id} {title}")).collect(),
            length: uses.values().sum(),
            whose: whose.to_string(),
            id: id.to_string(),
            title: title.to_string(),
            uses,
            passages,
        }
    }
}

impl Desk {
    /// The cards `view`'s turn may see, when only Family reads its chat: every desk's, and those
    /// on the peers' boards.
    pub(crate) fn seen_by(view: &View<'_>, now_ms: u64, shelf: &Shelf) -> Option<Self> {
        view.whole.then(|| {
            let reading = shelf.begin();
            let mut people = people(&BundleFriends::new(view.bundle_root).records());
            people.sort();
            let named = people.join("\n");
            let mut cards = Vec::new();
            let (open, folders) = OpenCards::read(view.bundle_root, |id, dir, page| {
                let log = std::fs::read_to_string(dir.join("log.md")).unwrap_or_default();
                let source = source(["own", id, &page.front, &page.body, &log, &named]);
                cards.push(shelf.card(source, || Card::own(id, page, &log, &people)));
            });
            // Keep the topic lookup's tie-break independent of directory listing order.
            cards.sort_by(|a, b| a.id.cmp(&b.id));
            let mut peers = Vec::new();
            let mut taught = Vec::new();
            for board in boards(view) {
                taught.push((board.who.clone(), board.lessons));
                let here = view.friend_id == Some(&board.friend_id);
                let ago = |at_ms| ago(now_ms.saturating_sub(at_ms));
                let age = format!(
                    "from {} ({} ago; its last message was {} ago)",
                    ouro_arc::format_iso8601_utc(board.at_ms),
                    ago(board.at_ms),
                    ago(board.heard_ms)
                );
                let new = board.rows.into_iter();
                peers.extend(
                    new.filter(|row| !folders.contains_key(&row.id))
                        .map(|row| Theirs {
                            who: board.who.clone(),
                            age: age.clone(),
                            here,
                            row,
                        }),
                );
            }
            for t in peers.iter().filter(|t| !closed(&t.row.status)) {
                let row = &t.row;
                let lines = [&row.next].into_iter().chain(&row.waiting).chain(&row.said);
                let parts = ["peer", &t.who, &named, &row.id, &row.title];
                let source = source(parts.into_iter().chain(lines.map(String::as_str)));
                cards.push(shelf.card(source, || Card::theirs(t, &people)));
            }
            let (index, folders) = shelf.keep(reading, cards, folders);
            Self {
                index,
                open,
                folders,
                peers,
                taught,
                bundle_root: view.bundle_root.to_path_buf(),
                shown: view.shown.clone(),
                named: Mutex::default(),
            }
        })
    }

    /// How much `word` says about which card is meant: more the fewer cards use it, up to 1 for a
    /// word only one uses, however many cards there are.
    fn rarity(&self, word: &str) -> f64 {
        let Index { cards, used_by } = &*self.index;
        match used_by.get(word) {
            Some(&n) if n == 1 || n * COMMON <= cards.len() => {
                let cards = cards.len() as f64;
                (cards / n as f64).ln() / cards.ln().max(1.0)
            }
            _ => 0.0,
        }
    }

    /// The card that fits `topic` best (BM25, its title counting extra), if a passage of it fits.
    fn best(&self, topic: &Topic) -> Option<&Card> {
        let cards = &self.index.cards;
        let total: usize = cards.iter().map(|c| c.length).sum();
        let average = (total as f64 / cards.len() as f64).max(1.0);
        let words: Vec<(&str, f64)> = topic
            .0
            .iter()
            .map(|(word, weight)| (word.as_str(), weight * self.rarity(word)))
            .filter(|(_, worth)| *worth > 0.0)
            .collect();
        let fit = |card: &Card| -> f64 {
            // Its 0/0 would outrank every other card where a NaN is positive, as on Apple silicon.
            if card.length == 0 {
                return 0.0;
            }
            let words = words.iter().map(|(word, worth)| {
                let used = card.uses.get(*word).copied().unwrap_or(0) as f64;
                let title = if card.named.contains(*word) { 2.0 } else { 0.0 };
                worth * (used * 2.2 / (used + 1.2 * card.length as f64 / average) + title)
            });
            words.sum()
        };
        cards
            .iter()
            .map(|card| (&**card, fit(card)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(card, _)| card)
            .filter(|card| card.passages.iter().any(|p| self.fits(p, topic) >= PASSAGE))
    }

    fn fits(&self, passage: &Passage, topic: &Topic) -> f64 {
        let shared: f64 = topic
            .0
            .iter()
            .filter(|(word, _)| passage.uses(word))
            .map(|(word, weight)| weight * self.rarity(word))
            .sum();
        shared / (10.0 + passage.words.len() as f64).sqrt()
    }

    /// What the cards say that a turn should have in front of it, within what `room` gives for the
    /// tokens that are shown whatever it says: first the
    /// newest a person said on the open card and what they said there that fits `topic`, then its
    /// next step, then the cards named in this chat whose plan changed, the one talked about last
    /// first, then the open card's other lines. What there is no room for is named with where to
    /// read it, and counts as not shown.
    pub(crate) fn cards(
        &self,
        topic: &Topic,
        history: &[Message],
        asked: Option<&Message>,
        mut room: impl FnMut(f64) -> f64,
        redactor: &SecretRedactor,
    ) -> Cards {
        let mut excerpt = self.related(topic, history, redactor);
        let mut changed = self.changed(history.iter().chain(asked), redactor);
        let mut named = self.named.lock().unwrap_or_else(PoisonError::into_inner);
        // A turn is told once of what had no room. The next one starts without this and hears again.
        changed.retain(|c| !named.contains(&c.key()));
        if let Some(excerpt) = &mut excerpt {
            let lines = &mut excerpt.lines;
            lines.retain(|l| l.rank <= Rank::Said || !named.contains(&l.text()));
        }
        let render = |excerpt: &Option<Excerpt>, changed: &[Change]| Cards {
            related: excerpt.as_ref().and_then(Excerpt::render),
            changed: self.list(changed),
        };
        let lines = excerpt.as_ref().map_or(0, |e| e.lines.len());
        let turn = |excerpt: &Option<Excerpt>, rank: Rank| {
            let lines = excerpt.iter().flat_map(|e| e.lines.iter().enumerate());
            let lines = lines.filter(|(_, l)| l.rank == rank);
            lines.map(|(at, _)| at).collect::<Vec<_>>()
        };
        // The cards are numbered after the lines.
        let mut order = turn(&excerpt, Rank::Newest);
        let said = turn(&excerpt, Rank::Said);
        let newest = order.clone();
        // A person's newest words, and the first that fit, are shown however long they are.
        // told: the excerpt's last line says how many aren't shown
        let always: Vec<usize> = order.iter().take(2).chain(said.first()).copied().collect();
        // Their words that fit, and the newer ones that may have changed those, don't wait for the
        // rest of a turn to leave room.
        let fits = |at: &usize| excerpt.as_ref().is_some_and(|e| e.lines[*at].fits);
        let words = match said.is_empty() {
            true => newest.iter().rposition(fits).map_or(0, |at| at + 1),
            false => newest.len() + said.len(),
        };
        order.extend(said);
        order.extend(turn(&excerpt, Rank::Next));
        order.extend((0..changed.len()).map(|at| lines + at));
        order.extend(turn(&excerpt, Rank::Rest));
        let quotes: Vec<bool> = (excerpt.iter().flat_map(|e| &e.lines))
            .map(|l| l.quotes)
            .chain(changed.iter().map(|c| {
                // The open card's step, when the chat names it too.
                let step = excerpt.as_ref().and_then(|e| e.step.as_deref());
                let rest = step.and_then(|id| c.start.strip_prefix(id));
                rest.is_some_and(|rest| rest.starts_with([',', ':']))
            }))
            .collect();
        let own = changed.iter().position(|c| c.own);
        let mut tokens = render(&excerpt, &changed).tokens();
        let mut show = |at: usize, shown: bool| {
            match &mut excerpt {
                Some(excerpt) if at < lines => excerpt.lines[at].shown = shown,
                _ => changed[at - lines].shown = shown,
            }
            render(&excerpt, &changed).tokens()
        };
        // The ids can leave no room for any card's news, and then one a turn still shows.
        let alone = own.map_or(0.0, |own| {
            let alone = show(lines + own, true);
            show(lines + own, false);
            alone
        });
        // Older words don't show without the newer ones that may have changed them.
        let mut left_out = false;
        let (mut limit, mut crowded) = (CARD_TOKENS, false);
        for n in 0..=order.len() {
            if n == words {
                limit = room(tokens);
                crowded = alone > limit;
            }
            let Some(&at) = order.get(n).filter(|at| !(left_out && quotes[**at])) else {
                continue;
            };
            let with = show(at, true);
            if with > limit && !always.contains(&at) {
                show(at, false);
                left_out |= newest.contains(&at);
            } else {
                tokens = with;
            }
        }
        if let Some(excerpt) = excerpt.as_mut().filter(|_| left_out) {
            for line in &mut excerpt.lines {
                line.start = line.date.take().unwrap_or(std::mem::take(&mut line.start));
            }
        }
        // Nobody here can open a peer's card, so each turn shows one even over the budget.
        if !changed.iter().any(|c| !c.own && c.shown)
            && let Some(peers) =
                (0..changed.len()).find(|at| !changed[*at].own && !(left_out && quotes[lines + at]))
        {
            changed[peers].shown = true;
        }
        if crowded
            && let Some(own) = own.filter(|own| !(left_out && quotes[lines + own]))
            && !changed.iter().any(|c| c.own && c.shown)
        {
            changed[own].shown = true;
        }
        let lines = excerpt.iter().flat_map(|e| &e.lines);
        named.extend(lines.filter(|l| !l.shown).map(Line::text));
        named.extend(changed.iter().filter(|c| !c.shown).map(Change::key));
        render(&excerpt, &changed)
    }

    /// The lines of the best card for a turn about `topic`: what people said on it, the
    /// newest words and then what fits before what doesn't, and the passage that fits best. Nothing that
    /// `history` already holds comes again, and a topic no card is about gets nothing. Every line
    /// is redacted first, so what was shown is recognised.
    fn related(
        &self,
        topic: &Topic,
        history: &[Message],
        redactor: &SecretRedactor,
    ) -> Option<Excerpt> {
        let card = self.best(topic)?;
        let clean = |text: &str| neutralize_turn_context_tags(&redactor.redact(text)).into_owned();
        // The newest in the log come first, then what fits best before the rest: an older line that
        // quotes them too may say something else.
        let (newest, rest): (Vec<_>, Vec<_>) = (card.passages.iter().enumerate())
            .filter(|(_, p)| p.said.is_some())
            .partition(|(_, p)| p.newest);
        // The log and the card often quote the same words.
        let said = |p: &'_ Passage| p.said.clone().unwrap_or_default();
        let mut heard: Vec<String> = newest.iter().map(|(_, p)| said(p)).collect();
        let mut rest: Vec<(usize, &Passage)> = rest
            .into_iter()
            .filter(|(_, p)| {
                let new = !heard.iter().any(|h| h.contains(&said(p)));
                heard.extend(new.then(|| said(p)));
                new
            })
            .collect();
        rest.sort_by_key(|(_, p)| self.fits(p, topic) <= 0.0);
        let room = RULINGS.saturating_sub(newest.len()).max(1);
        let past = rest.split_off(rest.len().min(room));
        let mut shown = newest;
        shown.extend(rest);
        shown.sort_by_key(|(at, _)| *at);
        let mut shown: Vec<&Passage> = shown.into_iter().map(|(_, p)| p).collect();
        let seen_line = |line: &str| {
            history
                .iter()
                .flat_map(|m| &m.content)
                .any(|block| match block {
                    ContentBlock::Text { text, .. } => text.contains(line),
                    ContentBlock::ToolResult { content, .. } => content.contains(line),
                    _ => false,
                })
        };
        let text_of = |p: &Passage| clean(p.text.trim_start_matches("- "));
        let file_of = |p: &Passage| {
            // Nobody here can open a peer's card, so its lines come whole.
            let dir = self.folders.get(&card.id).filter(|_| !p.file.is_empty())?;
            let dir = dir.strip_prefix(&self.bundle_root).unwrap_or(dir).display();
            Some(format!("{dir}/{}", p.file).replace('\\', "/"))
        };
        // How a passage's line starts, and what comes under that.
        let show = |p: &Passage| {
            let file = file_of(p);
            let brief = |text: &str| match &file {
                Some(file) => brief(text, file, p.more).replace('\n', " "),
                None => text.replace('\n', " "),
            };
            let text = text_of(p);
            // A line from the log comes under its entry, unless it is how the entry starts.
            match p.entry.as_deref().map(clean) {
                Some(entry) if entry.contains(&text) => (brief(&entry), None),
                Some(entry) => (brief(&entry), Some(brief(&text))),
                None => (brief(&text), None),
            }
        };
        // As its file has it, or as it was shown.
        let seen = |p: &Passage| {
            let (start, under) = show(p);
            text_of(p).lines().all(seen_line) || seen_line(&under.unwrap_or(start))
        };
        let rest = card.passages.iter();
        let mut best = rest
            .filter(|p| !shown.iter().any(|s| std::ptr::eq(*s, *p)))
            .max_by(|a, b| self.fits(a, topic).total_cmp(&self.fits(b, topic)));
        if best.is_some_and(|p| p.entry.is_some()) {
            // What the card plans now counts before what its log said once.
            let next = card.passages.iter().filter(|p| p.next && !seen(p));
            let next = next.map(|p| (self.fits(p, topic), p));
            let next = next.filter(|(fits, _)| *fits >= PASSAGE);
            let next = next.max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, p)| p);
            if next.is_some() {
                best = next.filter(|p| !shown.iter().any(|s| std::ptr::eq(*s, *p)));
            }
        }
        let past = past.into_iter().map(|(_, p)| p).filter(|p| !seen(p));
        let past = past.filter(|p| best.is_none_or(|best| !std::ptr::eq(*p, best)));
        let past = past.map(&file_of).collect();
        shown.extend(best);
        let lines = shown.into_iter().filter(|p| !seen(p)).map(|p| {
            let (start, under) = show(p);
            let fits = self.fits(p, topic) > 0.0;
            Line {
                fits,
                date: p.date.as_deref().filter(|_| under.is_some()).map(&clean),
                rank: match p {
                    p if p.newest => Rank::Newest,
                    p if p.said.is_some() && fits => Rank::Said,
                    p if p.next => Rank::Next,
                    _ => Rank::Rest,
                },
                start,
                under,
                quotes: p.quotes,
                file: file_of(p),
                shown: false,
            }
        });
        let lines: Vec<Line> = lines.collect();
        (!lines.is_empty()).then(|| Excerpt {
            head: format!(
                "{}{OPEN_CARD}{} ({}) already says this about it; what a person said there \
                 stands until they change it:",
                clean(&card.whose),
                card.id,
                clean(&card.title)
            ),
            lines,
            past,
            step: (card.passages.iter().any(|p| p.next && p.quotes)).then(|| card.id.clone()),
        })
    }

    /// The cards named in this chat whose plan now reads differently from anything in
    /// `history`, each read again from its file: another session may just have changed it. The
    /// one talked about last comes first.
    fn changed<'a>(
        &self,
        history: impl IntoIterator<Item = &'a Message>,
        redactor: &SecretRedactor,
    ) -> Vec<Change> {
        // What a person or the agent wrote names a card; what the harness or a tool showed doesn't.
        let mut named = String::new();
        let mut held = String::new();
        for message in history {
            named.push_str(&spoken(message));
            for block in &message.content {
                match block {
                    ContentBlock::ToolUse { input, .. } => named.push_str(&input.to_string()),
                    ContentBlock::Text { text, .. } => held.push_str(text),
                    ContentBlock::ToolResult { content, .. } => held.push_str(content),
                    _ => {}
                }
                named.push('\n');
                held.push('\n');
            }
        }
        let clean = |text: &str| {
            let text = redactor.redact(text);
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            neutralize_turn_context_tags(&line).into_owned()
        };
        let own = self.folders.iter().filter_map(|(id, dir)| {
            let at = named.rfind(id.as_str())?;
            let page = Page::read(dir)?;
            let (start, news) = match page.closed() {
                Some(now) => (String::new(), format!("{id} is now {now}")),
                None => {
                    let next = clean(first_sentence(&page.next_step()?.0));
                    (format!("{id}, next: "), next)
                }
            };
            let usual = self.bundle_root.join("desk").join(id) == *dir;
            let id = match usual {
                true => id.clone(),
                false => format!("{id} (in {})", dir.display()),
            };
            Some(Change {
                heading: HERE.to_string(),
                own: true,
                at: Some(at),
                id,
                start,
                news,
                shown: false,
            })
        });
        let theirs = self.peers.iter().filter_map(|t| {
            let row = &t.row;
            let at = named.rfind(&row.id);
            let change = |start: String, news: String| Change {
                heading: format!(
                    "{}'s board {}; look, and say so if you see something:",
                    clean(&t.who),
                    t.age
                ),
                own: false,
                at,
                id: clean(&row.id),
                start,
                news,
                shown: false,
            };
            if closed(&row.status) {
                let now = clean(&format!("{} is now {}", row.id, row.status));
                return at.map(|_| change(String::new(), now));
            }
            let waiting: Vec<String> = row.waiting.iter().map(|w| clean(w)).collect();
            let mut next = first_sentence(&row.next).to_string();
            if row.next.ends_with(MORE) && !next.ends_with(MORE) {
                next.push_str(MORE);
            }
            let news = clean(&format!("{next} {}", waiting.join(" ")));
            let shown = (t.here || at.is_some()) && !news.is_empty();
            shown.then(|| change(format!("{}: ", clean(&row.id)), news))
        });
        let mut news: Vec<Change> = own.chain(theirs).collect();
        if news.is_empty() {
            return news;
        }
        let had = plain(&format!("{named}{held}"));
        // Two cards can have the same step, and then one of them having been shown says nothing of
        // the other.
        let steps: Vec<String> = news.iter().map(|c| plain(&c.news)).collect();
        news.retain(|c| {
            let step = plain(&c.news);
            match steps.iter().filter(|s| **s == step).count() {
                1 => !had.contains(&step),
                _ => !had.contains(&plain(&format!("{}{}", c.start, c.news))),
            }
        });
        news.sort_by_key(|c| std::cmp::Reverse(c.at));
        news
    }

    /// `changed` under their headings: the lines of those shown, then the others by id.
    fn list(&self, changed: &[Change]) -> Option<String> {
        let mut headings: Vec<&str> = Vec::new();
        for change in changed {
            if !headings.contains(&change.heading.as_str()) {
                headings.push(&change.heading);
            }
        }
        let mut lines: Vec<String> = Vec::new();
        for heading in headings {
            lines.push(heading.to_string());
            let (shown, left): (Vec<_>, Vec<_>) = changed
                .iter()
                .filter(|c| c.heading == heading)
                .partition(|c| c.shown);
            lines.extend(shown.iter().map(|c| format!("- {}{}", c.start, c.news)));
            if let Some(first) = left.first() {
                let ids: Vec<&str> = left.iter().map(|c| c.id.as_str()).collect();
                let read = if first.own { MORE_HERE } else { MORE_THERE };
                lines.push(format!("- {}: {}", read, ids.join(", ")));
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// Who said go to what, on the card a turn about `topic` opens and on those its chat names,
    /// each read again from its file. What `history` holds already isn't told again.
    pub(crate) fn gos(
        &self,
        topic: &Topic,
        history: &[Message],
        asked: Option<&Message>,
        arc: &ArcStore,
        redactor: &SecretRedactor,
    ) -> Option<String> {
        let (mut named, mut held) = (String::new(), String::new());
        for message in history.iter().chain(asked) {
            named.push_str(&spoken(message));
            for block in &message.content {
                match block {
                    ContentBlock::ToolUse { input, .. } => named.push_str(&input.to_string()),
                    ContentBlock::Text { text, .. } => held.push_str(text),
                    _ => {}
                }
                named.push('\n');
                held.push('\n');
            }
        }
        let best = self.best(topic).map(|card| card.id.as_str());
        let mut cards: Vec<_> = (self.folders.iter())
            .filter_map(|(id, dir)| {
                let at = named.rfind(id.as_str());
                let opened = best == Some(id.as_str());
                (opened || at.is_some()).then_some(((opened, at), id, dir))
            })
            .collect();
        cards.sort_by_key(|(order, ..)| std::cmp::Reverse(*order));
        let had = plain(&held);
        let clean = |line: &str| neutralize_turn_context_tags(&redactor.redact(line)).into_owned();
        let mut lines = Vec::new();
        for (_, id, dir) in cards {
            let Some(page) = Page::read(dir).filter(|page| page.closed().is_none()) else {
                continue;
            };
            let room = GOS - lines.len();
            lines.extend(go::told(
                id,
                &page,
                &had,
                &clean,
                (arc, &self.shown),
                &self.bundle_root,
                room,
            ));
            // told: the next step shows the others, since the history doesn't hold them
            if lines.len() >= GOS {
                break;
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// [`Self::cards`], [`Self::gos`] and [`lessons::again`] for a turn already running, as its news.
    pub(crate) fn news(
        &self,
        history: &[Message],
        arc: &ArcStore,
        redactor: &SecretRedactor,
    ) -> Vec<String> {
        let topic = Topic::step(history);
        let cards = self.cards(&topic, history, None, |_| CARD_TOKENS, redactor);
        let again = lessons::again(self, history, redactor);
        let gos = self.gos(&topic, history, None, arc, redactor);
        let news = cards.changed.into_iter().chain(cards.related).chain(gos);
        let news = news.chain(again);
        news.map(|text| format!("{NEWS_PREFIX} {text}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CARD_TOKENS, Card, Desk, OpenCards, Page, Shelf, Topic, brief, cards_room, first_sentence,
        prose,
    };
    use crate::proprioception::now_board::View;
    use crate::proprioception::steering::Steering;
    use ouro_arc::ArcStore;
    use ouro_core::Message;
    use ouro_core::redact::SecretRedactor;
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Barrier};

    #[test]
    fn the_cards_get_what_the_rest_of_an_opening_leaves_as_the_model_counts_it() {
        for (others, scale, counted) in [
            (10_000.0, 1.25, 740.0),
            (15_600.0, 1.25, 200.0),
            (19_400.0, 1.0, 300.0),
            (25_000.0, 1.0, 0.0),
            // A provider that counts too little makes them no longer.
            (10_000.0, 0.5, 370.0),
        ] {
            let room = cards_room(others, scale) * scale;
            assert!((room - counted).abs() < 0.01, "{others}, {scale}: {room}");
        }
    }

    /// A bundle whose desk has `cards` open cards with long logs.
    fn desk_of(cards: usize) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("agent.json"), "{}").unwrap();
        fs::create_dir(temp.path().join("friends")).unwrap();
        for n in 0..cards {
            let dir = temp.path().join(format!("desk/site/page-{n}"));
            fs::create_dir_all(&dir).unwrap();
            let task = format!("---\ntitle: Page {n}\nstatus: processing\n---\n");
            let next = format!("**Next step:** Paint the fence{n} by the gate.\n");
            fs::write(dir.join("task.md"), task + &next).unwrap();
            let lines = (0..40).map(|at| {
                format!("- Day {at}: walked by gate{n}, barn{n} and mill{n} with paint{at}.\n")
            });
            fs::write(dir.join("log.md"), lines.collect::<String>()).unwrap();
        }
        temp
    }

    fn seen(root: &Path, shelf: &Shelf) -> Desk {
        let arc = ArcStore::open_bundle(root).unwrap();
        let steering = Steering::new(Default::default(), Default::default());
        let view = View {
            arc: &arc,
            bundle_root: root,
            steering: &steering,
            session: "cli:desk",
            friend_id: None,
            whole: true,
            shown: Default::default(),
            copies: None,
            hours: 3,
            no_calls: None,
        };
        Desk::seen_by(&view, 0, shelf).unwrap()
    }

    fn parsed(shelf: &Shelf) -> u64 {
        shelf.parsed.load(Ordering::SeqCst)
    }

    fn shown(desk: &Desk, about: &str) -> Option<String> {
        let message = Message::user_text(about);
        let topic = Topic::opening(&message, &[]);
        desk.cards(
            &topic,
            &[],
            None,
            |_| CARD_TOKENS,
            &SecretRedactor::default(),
        )
        .related
    }

    #[test]
    fn turns_that_start_together_share_one_index() {
        let temp = desk_of(200);
        let shelf = Shelf::default();
        let start = Barrier::new(10);
        let turn = || {
            start.wait();
            seen(temp.path(), &shelf)
        };
        let desks: Vec<Desk> = std::thread::scope(|s| {
            let turns: Vec<_> = (0..10).map(|_| s.spawn(turn)).collect();
            turns.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let after = parsed(&shelf);
        let later = seen(temp.path(), &shelf);
        assert_eq!(parsed(&shelf), after);
        assert_eq!(later.index.cards.len(), 200);
        for desk in &desks {
            assert!(Arc::ptr_eq(&desk.index, &later.index));
            assert!(Arc::ptr_eq(&desk.folders, &later.folders));
        }
    }

    #[test]
    fn only_a_changed_card_is_parsed_again_and_a_running_turn_keeps_what_it_read() {
        let temp = desk_of(20);
        let shelf = Shelf::default();
        let before = seen(temp.path(), &shelf);
        assert_eq!(parsed(&shelf), 20);
        let log = temp.path().join("desk/site/page-7/log.md");
        let ask = "Which quay does the harbour ferry leave from?";
        // Two edits of one size, with the first one's time put back on the file.
        for (n, quay) in [(21, "north"), (22, "south")] {
            let time = fs::metadata(&log).unwrap().modified().unwrap();
            let line = format!("- The harbour ferry leaves from the {quay} quay.\n");
            fs::write(&log, line).unwrap();
            let file = fs::File::options().write(true).open(&log).unwrap();
            file.set_modified(time).unwrap();
            let after = seen(temp.path(), &shelf);
            assert_eq!(parsed(&shelf), n);
            assert!(shown(&after, ask).unwrap().contains(quay));
            assert_eq!(
                shown(&after, ask),
                shown(&seen(temp.path(), &Shelf::default()), ask)
            );
        }
        assert_eq!(shown(&before, ask), None);
        assert!(
            shown(&before, "gate7 barn7 mill7")
                .unwrap()
                .contains("mill7")
        );
        drop(before);
        seen(temp.path(), &shelf);
        // Neither the first card nor the one in between is kept once no turn uses it.
        assert_eq!(shelf.held().cards.len(), 20);
    }

    #[test]
    fn a_new_family_name_finds_the_words_that_person_said() {
        let temp = desk_of(3);
        let shelf = Shelf::default();
        let log = temp.path().join("desk/site/page-1/log.md");
        fs::write(log, "- Robin said \"keep the old gate green\" on Monday.\n").unwrap();
        let said = |desk: &Desk| {
            let cards = desk.index.cards.iter();
            cards.flat_map(|c| &c.passages).any(|p| p.said.is_some())
        };
        assert!(!said(&seen(temp.path(), &shelf)));
        let robin = json!({"id": "robin", "name": "Robin Vale", "trustLevel": "family"});
        fs::write(temp.path().join("friends/robin.json"), robin.to_string()).unwrap();
        assert!(said(&seen(temp.path(), &shelf)));
    }

    /// In one real turn a progress list right under the next step came along whole.
    #[test]
    fn a_next_step_ends_where_a_list_a_heading_or_a_table_starts() {
        let step = "Paint the harbour gate\nbefore the ferry leaves.";
        for (after, follows) in [
            ("- [x] Bought the harbour paint and brushes", true),
            ("  * Bought the harbour paint and brushes", true),
            ("1. Buy the harbour paint and brushes", true),
            ("4. Buy the harbour paint and brushes", false),
            ("## The harbour paint and the brushes", true),
            ("| Buy the harbour paint | delivered |", true),
            ("#12 has the harbour paint and brushes", false),
            ("2027-01-01 the harbour paint arrived here", false),
        ] {
            for end in ["\n", "\r\n"] {
                let body = format!("**Next step:** {step}\n{after}\n\nMore.\n").replace('\n', end);
                let page = Page::parse(&format!("---\nstatus: processing\n---\n{body}")).unwrap();
                let (next, more) = page.next_step().unwrap();
                assert!(next.ends_with("leaves.") == follows, "{after}: {next}");
                assert_eq!(more, follows && !after.starts_with('#'), "{after}");
                let card = Card::own("site/gate", &page, "", &[]);
                let text = &card.passages.iter().find(|p| p.next).unwrap().text;
                assert!(text.ends_with("leaves.") == follows, "{after}: {text}");
            }
        }
        // A step that is itself a list, or introduces one, is every item still open.
        let page = |body: &str| Page::parse(&format!("---\nstatus: blocked\n---\n{body}")).unwrap();
        let list = page("**Next step:**\n- [x] Buy brushes\n- [ ] Paint the gate\n- Wait.\n");
        let open = "- [ ] Paint the gate\n- Wait.";
        assert_eq!(list.next_step(), Some((open.into(), true)));
        let card = Card::own("site/gate", &list, "", &[]);
        assert_eq!(card.passages[0].text, format!("**Next step:**\n{open}"));
        let both = "**Paint it only when:**\n1. Pat says yes\n2. The rain has stopped";
        let named = page(&format!("**Next step:** {both}\n\nMore.\n"));
        assert_eq!(named.next_step(), Some((both.into(), false)));
        assert_eq!(page("**Next step:**\n## Log\n").next_step(), None);
        // A ticked item goes with its wrapped lines, and the step says something was left out.
        let wrapped = page(
            "**Next step:**\n- [x] Buy paint\n  from the shop\n- [ ] Put an [x] on the form\n",
        );
        let open = "- [ ] Put an [x] on the form";
        assert_eq!(wrapped.next_step(), Some((open.into(), true)));
        let met = page("**Next step:** Book it, but only when:\n- [x] Pat says yes\n");
        let book = "Book it, but only when:";
        assert_eq!(met.next_step(), Some((book.into(), true)));
    }

    /// The excerpt of one card was 3,800 characters.
    #[test]
    fn a_long_line_keeps_two_sentences_and_every_quotation_and_names_its_file() {
        let temp = desk_of(3);
        let root = temp.path();
        let pat = json!({"id": "pat", "name": "Pat", "trustLevel": "family"});
        fs::write(root.join("friends/pat.json"), pat.to_string()).unwrap();
        let filler = "The tide table was copied out again. ".repeat(40);
        let dir = root.join("desk/site/page-1");
        let step = format!("Ask the harbour ferry crew. Then book two places now. {filler}");
        let task = format!("---\ntitle: Ferry\nstatus: processing\n---\n**Next step:** {step}\n");
        fs::write(dir.join("task.md"), task).unwrap();
        let log = format!(
            "## Monday\n\n{filler}Pat: \"never book the ferry at night. It rolls.\" {filler}\n"
        );
        fs::write(dir.join("log.md"), log).unwrap();
        let desk = seen(root, &Shelf::default());
        let ask = Message::user_text("Should I book the harbour ferry crew?");
        let related = |history: &[Message]| {
            let topic = Topic::opening(&ask, &[]);
            desk.cards(
                &topic,
                history,
                None,
                |_| CARD_TOKENS,
                &SecretRedactor::default(),
            )
            .related
        };
        let text = related(&[]).unwrap();
        let tide = "The tide table was copied out again.";
        let said = "\"never book the ferry at night. It rolls.\"";
        for line in [
            format!(
                "- Monday: {tide} {tide} … {tide} Pat: {said} … [cut; desk/site/page-1/log.md has the rest]"
            ),
            "- **Next step:** Ask the harbour ferry crew. Then book two places now. … [cut; \
             desk/site/page-1/task.md has the rest]"
                .to_string(),
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        // What was shown cut is known again.
        assert_eq!(related(&[Message::user_text(&text)]), None);
    }

    /// Each step of a turn looks again, and would otherwise pour out what its opening left.
    #[test]
    fn what_had_no_room_waits_for_the_next_turn() {
        let temp = desk_of(0);
        let root = temp.path();
        let long = "a coil of rope and a spare oar and ".repeat(40);
        let ids: Vec<String> = (0..4).map(|n| format!("site/crate-{n}")).collect();
        for id in &ids {
            let dir = root.join("desk").join(id);
            fs::create_dir_all(&dir).unwrap();
            let task =
                format!("---\nstatus: processing\n---\n**Next step:** Pack {id} with {long}.\n");
            fs::write(dir.join("task.md"), task).unwrap();
        }
        let shelf = Shelf::default();
        let ask = Message::user_text(ids.join(", "));
        let redactor = SecretRedactor::default();
        let desk = seen(root, &shelf);
        let arc = ArcStore::open_bundle(root).unwrap();
        let opening = desk.cards(
            &Topic::default(),
            &[],
            Some(&ask),
            |_| CARD_TOKENS,
            &redactor,
        );
        let opening = opening.changed.unwrap();
        assert!(opening.contains("site/crate-3, next: Pack"), "{opening}");
        assert!(opening.contains("site/crate-1, site/crate-0"), "{opening}");
        let history = [ask, Message::user_text(&opening)];
        assert_eq!(desk.news(&history, &arc, &redactor), Vec::<String>::new());
        let next = seen(root, &shelf)
            .news(&history, &arc, &redactor)
            .join("\n");
        assert!(next.contains(", next: Pack site/crate-"), "{next}");
        assert!(!next.contains("site/crate-3"), "{next}");
    }

    /// Every turn that works with a card hears whether somebody said go, and hears it once.
    #[test]
    fn an_idea_being_talked_through_says_so_to_the_next_strand() {
        let temp = desk_of(9);
        let root = temp.path();
        for n in 0..9 {
            let task = format!("---\ntitle: Page {n}\nstatus: drafting\n---\nMusing.\n");
            fs::write(root.join(format!("desk/site/page-{n}/task.md")), task).unwrap();
        }
        let arc = ArcStore::open_bundle(root).unwrap();
        let redactor = SecretRedactor::default();
        let desk = seen(root, &Shelf::default());
        let gos = |history: &[Message], asked: &str| {
            let asked = Message::user_text(asked);
            desk.gos(&Topic::default(), history, Some(&asked), &arc, &redactor)
        };
        assert_eq!(gos(&[], "Good morning"), None);
        let one = gos(&[], "A job's results for site/page-4 are in.").unwrap();
        assert!(
            one.starts_with("site/page-4 is still being talked about"),
            "{one}"
        );
        let held = [Message::user_text(&one)];
        assert_eq!(gos(&held, "And site/page-4?"), None);
        // The ones named last come first, and the rest at the next step.
        let all: Vec<String> = (0..9).map(|n| format!("site/page-{n}")).collect();
        let first = gos(&[], &all.join(", ")).unwrap();
        assert_eq!(first.lines().count(), 6);
        assert!(first.starts_with("site/page-8 "), "{first}");
        let next = gos(&[Message::user_text(&first)], &all.join(", ")).unwrap();
        assert_eq!(next.lines().count(), 3);
        // A closed card has nothing left to start.
        fs::write(
            root.join("desk/site/page-4/task.md"),
            "---\nstatus: done\n---\n",
        )
        .unwrap();
        assert_eq!(gos(&[], "site/page-4"), None);
    }

    /// Words somebody said, and who said them, outlast any cut.
    #[test]
    fn a_cut_line_keeps_short_answers_and_who_gave_them() {
        let tide = "The tide table was copied out again.";
        let after = format!("{tide} {tide} {tide} {tide}");
        let cut = "… [cut; log.md has the rest]";
        for (said, kept) in [
            ("I asked Pat about the ferry. Pat: \"No, don't.\"", true),
            (
                "Pat rang back after lunch instead. \"Never at night.\"",
                true,
            ),
            (
                "The shelf is 6\" wide. Pat: \"Never at night. Go by day.\"",
                false,
            ),
            ("Pat: \"Never book it at night. Only if it's calm.", false),
            ("Pat: 'Never book it at night. Only if it's calm.'", false),
            (
                "Pat: \u{201e}Never book it at night. Only if calm.\u{201c}",
                false,
            ),
        ] {
            let text = format!("{tide} {tide} {tide} {said} {after}");
            // Three words or fewer go with the sentence after them.
            let whole = format!("{tide} {tide} … {said} {tide} {cut}");
            let expected = if kept { &whole } else { &text };
            assert_eq!(&brief(&text, "log.md", false), expected);
        }
        // Conditions are never cut, listed on their own lines or on one.
        for list in [
            "Do not pay for the boat until:\n1. Pat says yes.\n2. The vet agrees.\n3. It is calm.",
            "Do not pay until: 1. Pat says yes",
        ] {
            assert_eq!(first_sentence(list), list);
            assert_eq!(brief(list, "log.md", false), list);
        }
        let steps = "**Next step:**\n- Paint the gate\n- Oil the lock\n- Ring the harbour office \
                     about the key and the lamp";
        let short = "**Next step:**\n- Paint the gate - Oil the lock … [cut; log.md has the rest]";
        assert_eq!(brief(steps, "log.md", false), short);
        let more = "Book the boat … [more under it in log.md]";
        assert_eq!(brief("Book the boat", "log.md", true), more);
    }

    #[test]
    fn a_reading_that_ends_late_does_not_replace_a_newer_one() {
        let temp = desk_of(3);
        let shelf = Shelf::default();
        let early = shelf.begin();
        let old = seen(temp.path(), &shelf);
        let log = temp.path().join("desk/site/page-1/log.md");
        fs::write(log, "- The harbour ferry leaves from the north quay.\n").unwrap();
        let new = seen(temp.path(), &shelf);
        let folders = (*old.folders).clone();
        let (late, _) = shelf.keep(early, old.index.cards.clone(), folders);
        assert!(!Arc::ptr_eq(&late, &new.index));
        assert!(Arc::ptr_eq(&seen(temp.path(), &shelf).index, &new.index));
        assert_eq!(parsed(&shelf), 4);
    }

    #[test]
    fn lf_and_crlf_card_inventory_preserves_the_pages() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("agent.json"), "{}").unwrap();
        for ending in ["\n", "\r\n"] {
            for (slug, status) in [
                ("open", "processing"),
                ("paused", "paused"),
                ("done", "done"),
                ("cancelled", "cancelled"),
            ] {
                let dir = root.join("desk/site").join(slug);
                fs::create_dir_all(&dir).unwrap();
                let body = "## Steps\n\n| Step | State |\n|---|---|\n| paint | pending |\n"
                    .replace('\n', ending);
                let raw = format!("---\ntitle: 'Paint the gate'\nstatus: {status}\n---\n")
                    .replace('\n', ending)
                    + &body;
                let path = dir.join("task.md");
                fs::write(&path, &raw).unwrap();
                let page = Page::read(&dir).expect("a readable card in either encoding");
                assert_eq!(page.field("title").as_deref(), Some("Paint the gate"));
                assert_eq!(page.body, body);
                assert_eq!(fs::read(path).unwrap(), raw.as_bytes());
            }
            let (open, folders) = OpenCards::read(root, |_, _, _| {});
            assert!(!open.partial, "{ending:?}");
            assert_eq!(folders.len(), 4);
            assert!(open.ids.iter().eq(["site/open"]));
        }
        for malformed in [
            "status: processing\n",
            "---\r\nstatus: processing\r\n",
            "---\nstatus: processing\n---not-a-delimiter\n",
        ] {
            assert!(Page::parse(malformed).is_none());
        }
        for opening in ["\n", "\r\n"] {
            for closing in ["\n", "\r\n"] {
                let raw = format!("---{opening}status: processing{opening}---{closing}body\r\n");
                let page = Page::parse(&raw).unwrap();
                assert_eq!(page.field("status").as_deref(), Some("processing"));
                assert_eq!(page.body, "body\r\n");
            }
        }
    }

    #[test]
    fn the_first_readable_card_decides_even_when_paused_or_finished() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = json!({"desks": {"other": root.join("other")}});
        fs::write(root.join("agent.json"), config.to_string()).unwrap();
        for (slug, first, later) in [
            ("paused", "paused", "processing"),
            ("done", "done", "processing"),
            ("cancelled", "cancelled", "processing"),
            ("open", "blocked", "done"),
            ("fallback", "unreadable", "processing"),
            ("unknown", "malformed", "processing"),
        ] {
            for (desk, status) in [("desk", first), ("other", later)] {
                let dir = root.join(desk).join("site").join(slug);
                fs::create_dir_all(&dir).unwrap();
                let file = dir.join("task.md");
                if status == "unreadable" {
                    fs::create_dir(file).unwrap();
                } else if status == "malformed" {
                    fs::write(file, "no frontmatter").unwrap();
                } else {
                    fs::write(file, format!("---\nstatus: {status}\n---\n")).unwrap();
                }
            }
        }
        let (open, folders) = OpenCards::read(root, |_, _, _| {});
        assert!(open.ids.iter().eq(["site/fallback", "site/open"]));
        assert!(open.partial);
        assert!(open.known.contains(&"site/paused".to_string()));
        assert_eq!(folders["site/paused"], root.join("desk/site/paused"));
        assert_eq!(folders["site/fallback"], root.join("other/site/fallback"));
    }

    #[test]
    fn unreadable_config_and_invalid_roots_leave_a_partial_desk() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = root.join("agent.json");
        let read = || OpenCards::read(root, |_, _, _| {}).0;
        assert!(read().partial);
        for bad in [
            "{",
            "[]",
            "null",
            r#"{"desks":null}"#,
            r#"{"desks":{"bad":""}}"#,
            r#"{"desks":{"bad":"~other"}}"#,
        ] {
            fs::write(&config, bad).unwrap();
            assert!(read().partial, "{bad}");
        }
        fs::write(&config, "{}").unwrap();
        assert!(!read().partial);
        let dir = root.join("team/site/launch");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
        let mixed = json!({"desks": {"ok": root.join("team"), "bad": 1}});
        fs::write(config, mixed.to_string()).unwrap();
        let open = read();
        assert!(open.partial && open.ids.contains("site/launch"));
    }

    #[test]
    fn code_blocks_are_left_out_and_a_fence_nobody_closed_hides_nothing() {
        let text = "one\n```text\ntold\n~~~\n```\ntwo\n- ~~~~\n  sent\n  ~~~\n  ~~~~\n\
                    1. ```text\n   told\n   ```\n> ```\n> told\n> ```\nthen\n\
                    ```so``` it goes\n```\nthree\n~~~\nfour";
        assert_eq!(
            prose(text),
            [
                "one",
                "two",
                "then",
                "```so``` it goes",
                "```",
                "three",
                "~~~",
                "four"
            ]
        );
    }

    #[test]
    fn a_block_indented_by_four_spaces_is_left_out_and_a_lists_own_text_is_kept() {
        let code = [
            "Send this:\n\n    told\n\n    told\n\nthen",
            "Send this:\n\n\ttold\n\nthen",
            "## Monday\n    told\nthen",
            "- Send this:\n\n      told\n\nthen",
            "1. Send this:\n\n       told\n\nthen",
            "- one\n\nSend this:\n\n    told\n\nthen",
            "```\nsent\n```\n    told\nthen",
            "> Send this:\n>\n>     told\n\nthen",
            "- Ari said:\n  > Send this:\n  >\n  >     told\n\nthen",
        ];
        for text in code {
            let kept = prose(text).join("\n");
            assert!(!kept.contains("told") && kept.ends_with("then"), "{text}");
        }
        for text in [
            "wrapped\n    on",
            "- one\n    - two\n        - three",
            "- one\n\n    - two\n\n        more of two",
            "10. one\n\n    more of one",
            "- one\n\n  more\n    wrapped",
            "Ask about\n    #12, then\n    tell Sam",
            "-\tone\n\n\tmore of one\n\n\t-\ttwo",
        ] {
            let all: Vec<_> = text.lines().map(str::trim).collect();
            assert_eq!(prose(text), all);
        }
    }

    #[test]
    fn a_list_items_text_after_a_fence_is_kept() {
        let text = "10. ```\n    sent\n    ```\n    Then tell Ari";
        assert_eq!(prose(text), ["Then tell Ari"]);
    }

    #[test]
    fn a_field_reads_as_its_author_wrote_it() {
        let front = [
            "bare: Move the shed",
            "single: 'Tonight''s list'",
            "double: \"Say \\\"done\\\" once\"",
            "folded: >-",
            "  Move the shed",
            "  before spring",
            "wrapped: 'Tonight''s",
            "  list'",
            "status: done",
        ];
        let page = Page {
            front: front.join("\n"),
            body: String::new(),
        };
        for (name, reads) in [
            ("bare", "Move the shed"),
            ("single", "Tonight's list"),
            ("double", "Say \"done\" once"),
            ("folded", "Move the shed before spring"),
            ("wrapped", "Tonight's list"),
            ("status", "done"),
        ] {
            assert_eq!(page.field(name).as_deref(), Some(reads));
        }
        assert_eq!(page.field("title"), None);
        assert_eq!(page.closed().as_deref(), Some("done"));
    }
}
