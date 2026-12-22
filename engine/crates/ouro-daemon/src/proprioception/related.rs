//! What the agent's own desk already says about what it is working on: the open card that fits
//! best and a person's words on it, in front of a turn before it answers or briefs anyone.
//!
//! Agreeing to look first doesn't make an agent look, so the turn looks for it: when it starts, by
//! the message and the exchange before it, and before each later step, by the guidance that came
//! and what the agent just did. It is information in the turn; no send waits for it.
//!
//! A chat that has worked with a card also hears when another session changes its plan or closes
//! it, so a person isn't left with a plan that was dropped.

use crate::proprioception::now_board::View;
use ouro_core::redact::SecretRedactor;
use ouro_core::{ContentBlock, Message, Role, Trust};
use ouro_mind::bundle::desk_roots;
use ouro_mind::now::NEWS_PREFIX;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Words that more than one card in this many uses say nothing about which card is meant.
const COMMON: usize = 4;
/// How many of a person's lines a card shows, newest first.
const RULINGS: usize = 4;
/// How many messages before this one the lookup reads, at half weight.
const EXCHANGE: usize = 4;

/// How well a card's best passage must fit the topic to be shown. Chosen by this lane's agent on
/// 2026-12-22 from 2,890 lookups in real chats, scored by the cards each went on to name and a
/// sample read by eye: lower, most cards were beside the point; here about half were on it. Fairly
/// sure; it only decides what is shown.
const PASSAGE: f64 = 0.45;

/// What a card says of itself: its fields and its body.
struct Page {
    front: String,
    body: String,
}

struct Card {
    /// `track/slug`.
    id: String,
    title: String,
    /// The words of its id and title.
    named: HashSet<String>,
    uses: HashMap<String, usize>,
    length: usize,
    /// What the card says now, then its log from the newest line back.
    passages: Vec<Passage>,
}

struct Passage {
    text: String,
    words: HashSet<String>,
    /// The longest thing it quotes a person saying.
    said: Option<String>,
}

/// The agent's open cards, read once for a turn.
pub(crate) struct Desk {
    cards: Vec<Card>,
    /// Every card's folder by its id, finished ones too.
    folders: BTreeMap<String, PathBuf>,
    /// How many cards use each word.
    used_by: HashMap<String, usize>,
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

fn split(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
}

/// The longest thing `line` quotes one of `people` saying: their name, then, in the same
/// sentence, their words in quotation marks.
fn quote(line: &str, people: &[String]) -> Option<String> {
    let mut sentences = Vec::new();
    let mut named = false;
    // Every second piece is inside quotation marks.
    for (i, piece) in line.split(['"', '\u{201c}', '\u{201d}']).enumerate() {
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
        .filter(|said| said.split_whitespace().count() > 2)
        .max_by_key(|said| said.len())
        .map(str::to_string)
}

impl Page {
    fn read(dir: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(dir.join("task.md")).ok()?;
        let (front, body) = raw
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))?;
        Some(Self {
            front: front.to_string(),
            body: body.to_string(),
        })
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.front.lines().find_map(|l| {
            let value = l.strip_prefix(name)?.strip_prefix(':')?;
            Some(value.trim().trim_matches(['"', '\'']))
        })
    }

    /// `done` or `cancelled`, once it is.
    fn closed(&self) -> Option<&str> {
        self.field("status")
            .filter(|s| matches!(*s, "done" | "cancelled"))
    }

    /// Its `**Next step:**` paragraph.
    fn next_step(&self) -> Option<&str> {
        let (_, rest) = self.body.split_once("**Next step:**")?;
        let next = rest.split("\n\n").next()?.trim();
        (!next.is_empty()).then_some(next)
    }
}

/// `text` as its bare words, so that a quote is found however it was wrapped or escaped.
fn plain(text: &str) -> String {
    let mut out = String::from(" ");
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if !word.is_empty() {
            out.push_str(&word.to_lowercase());
            out.push(' ');
        }
    }
    out
}

impl Card {
    /// The card in `dir`, unless it is finished or has none.
    fn read(id: &str, dir: &Path, people: &[String]) -> Option<Self> {
        let page = Page::read(dir)?;
        if page.closed().is_some() {
            return None;
        }
        let title = page.field("title").unwrap_or_default().to_string();
        let log = std::fs::read_to_string(dir.join("log.md")).unwrap_or_default();
        let passages: Vec<Passage> = page
            .body
            .lines()
            .chain(log.lines().rev())
            .map(str::trim)
            .filter(|line| line.split_whitespace().count() > 3)
            .map(|line| Passage {
                text: line.to_string(),
                words: split(line).collect(),
                said: quote(line, people),
            })
            .collect();
        let mut uses = HashMap::new();
        for word in passages.iter().flat_map(|p| split(&p.text)) {
            *uses.entry(word).or_insert(0) += 1;
        }
        Some(Self {
            named: split(&format!("{id} {title}")).collect(),
            length: uses.values().sum(),
            id: id.to_string(),
            title,
            uses,
            passages,
        })
    }
}

impl Desk {
    /// The cards `view`'s turn may see: every desk's, when only Family reads its chat.
    pub(crate) fn seen_by(view: &View<'_>) -> Option<Self> {
        view.whole.then(|| {
            let roots: Vec<_> = desk_roots(view.bundle_root)
                .into_iter()
                .map(|(_, root)| root)
                .collect();
            let people: Vec<String> = BundleFriends::new(view.bundle_root)
                .records()
                .into_iter()
                .filter(|f| f.trust_level == Trust::Family && f.kind.as_deref() != Some("agent"))
                .filter_map(|f| f.name.split_whitespace().next().map(str::to_string))
                .collect();
            Self::read(&roots, &people)
        })
    }

    /// Reads the open cards of every desk in `roots`; `people` are the names whose words count.
    fn read(roots: &[impl AsRef<Path>], people: &[String]) -> Self {
        let dirs = |dir: &Path| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with(['_', '.']))
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect::<Vec<_>>()
        };
        let folders: BTreeMap<String, PathBuf> = roots
            .iter()
            .flat_map(|root| dirs(root.as_ref()))
            .flat_map(|track| dirs(&track))
            .filter_map(|dir| {
                let name = |p: &Path| Some(p.file_name()?.to_string_lossy().into_owned());
                Some((format!("{}/{}", name(dir.parent()?)?, name(&dir)?), dir))
            })
            .collect();
        let cards: Vec<Card> = folders
            .iter()
            .filter_map(|(id, dir)| Card::read(id, dir, people))
            .collect();
        let mut used_by = HashMap::new();
        for word in cards.iter().flat_map(|c| c.uses.keys()) {
            *used_by.entry(word.clone()).or_insert(0) += 1;
        }
        Self {
            cards,
            folders,
            used_by,
        }
    }

    /// How much `word` says about which card is meant: more the fewer cards use it, up to 1 for a
    /// word only one uses, however many cards there are.
    fn rarity(&self, word: &str) -> f64 {
        match self.used_by.get(word) {
            Some(&n) if n == 1 || n * COMMON <= self.cards.len() => {
                let cards = self.cards.len() as f64;
                (cards / n as f64).ln() / cards.ln().max(1.0)
            }
            _ => 0.0,
        }
    }

    /// The card that fits `topic` best (BM25, its title counting extra), if a passage of it fits.
    fn best(&self, topic: &Topic) -> Option<&Card> {
        let total: usize = self.cards.iter().map(|c| c.length).sum();
        let average = (total as f64 / self.cards.len() as f64).max(1.0);
        let words: Vec<(&str, f64)> = topic
            .0
            .iter()
            .map(|(word, weight)| (word.as_str(), weight * self.rarity(word)))
            .filter(|(_, worth)| *worth > 0.0)
            .collect();
        let fit = |card: &Card| -> f64 {
            let words = words.iter().map(|(word, worth)| {
                let used = card.uses.get(*word).copied().unwrap_or(0) as f64;
                let title = if card.named.contains(*word) { 2.0 } else { 0.0 };
                worth * (used * 2.2 / (used + 1.2 * card.length as f64 / average) + title)
            });
            words.sum()
        };
        self.cards
            .iter()
            .map(|card| (card, fit(card)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(card, _)| card)
            .filter(|card| card.passages.iter().any(|p| self.fits(p, topic) >= PASSAGE))
    }

    fn fits(&self, passage: &Passage, topic: &Topic) -> f64 {
        let shared: f64 = topic
            .0
            .iter()
            .filter(|(word, _)| passage.words.contains(*word))
            .map(|(word, weight)| weight * self.rarity(word))
            .sum();
        shared / (10.0 + passage.words.len() as f64).sqrt()
    }

    /// The lines of the best card that a turn about `topic` should have in front of it: what people
    /// said on it, newest first, then the passage that fits best. Nothing that `history` already
    /// holds comes again, and a topic no card is about gets nothing. Every line is redacted
    /// first, so what was shown is recognised.
    pub(crate) fn related(
        &self,
        topic: &Topic,
        history: &[Message],
        redactor: &SecretRedactor,
    ) -> Option<String> {
        let card = self.best(topic)?;
        let clean = |text: &str| neutralize_turn_context_tags(&redactor.redact(text)).into_owned();
        let mut heard: Vec<&str> = Vec::new();
        let mut shown: Vec<&Passage> = Vec::new();
        for p in &card.passages {
            let Some(said) = &p.said else { continue };
            // The log and the card often quote the same words.
            if shown.len() < RULINGS && !heard.iter().any(|h| h.contains(said.as_str())) {
                heard.push(said);
                shown.push(p);
            }
        }
        let best = card
            .passages
            .iter()
            .filter(|p| !shown.iter().any(|s| std::ptr::eq(*s, *p)))
            .max_by(|a, b| self.fits(a, topic).total_cmp(&self.fits(b, topic)));
        shown.extend(best);
        let seen = |line: &str| {
            history
                .iter()
                .flat_map(|m| &m.content)
                .any(|block| match block {
                    ContentBlock::Text { text, .. } => text.contains(line),
                    ContentBlock::ToolResult { content, .. } => content.contains(line),
                    _ => false,
                })
        };
        let lines: Vec<String> = shown
            .iter()
            .map(|p| clean(&p.text))
            .filter(|line| !seen(line))
            .map(|line| format!("- {}", line.trim_start_matches("- ")))
            .collect();
        (!lines.is_empty()).then(|| {
            format!(
                "your open card {} ({}) already says this about it; what a person said there \
                 stands until they change it:\n{}",
                card.id,
                clean(&card.title),
                lines.join("\n")
            )
        })
    }

    /// The cards this chat has worked with whose plan now reads differently from anything in
    /// `history`, each read again from its file: another session may just have changed it.
    pub(crate) fn changed(&self, history: &[Message], redactor: &SecretRedactor) -> Option<String> {
        // What the agent itself wrote and what the harness showed it. A card in a listing that a
        // tool returned is not one the chat has worked with.
        let mut named = String::new();
        let mut held = String::new();
        for block in history.iter().flat_map(|m| &m.content) {
            match block {
                ContentBlock::Text { text, .. } => named.push_str(text),
                ContentBlock::ToolUse { input, .. } => named.push_str(&input.to_string()),
                ContentBlock::ToolResult { content, .. } => held.push_str(content),
                _ => {}
            }
            named.push('\n');
            held.push('\n');
        }
        let clean = |text: &str| neutralize_turn_context_tags(&redactor.redact(text)).into_owned();
        let mut changes = self
            .folders
            .iter()
            .filter(|(id, _)| named.contains(id.as_str()))
            .filter_map(|(id, dir)| {
                let page = Page::read(dir)?;
                Some(match page.closed() {
                    Some(closed) => (format!("{id} is now {closed}"), String::new()),
                    None => (format!("{id}, next: "), clean(page.next_step()?)),
                })
            })
            .peekable();
        changes.peek()?;
        let had = plain(&format!("{named}{held}"));
        let lines: Vec<String> = changes
            .filter(|(card, next)| {
                let news = if next.is_empty() { card } else { next };
                !had.contains(&plain(news))
            })
            .map(|(card, next)| {
                let next: Vec<&str> = next.split_whitespace().collect();
                format!("- {card}{}", next.join(" "))
            })
            .collect();
        (!lines.is_empty()).then(|| {
            format!(
                "cards this chat has worked with, as they read now; if you told anyone \
                 something else, tell them:\n{}",
                lines.join("\n")
            )
        })
    }

    /// [`Self::changed`] and [`Self::related`] for a turn already running, as its news.
    pub(crate) fn news(&self, history: &[Message], redactor: &SecretRedactor) -> Vec<String> {
        let changed = self.changed(history, redactor);
        let related = self.related(&Topic::step(history), history, redactor);
        let news = changed.into_iter().chain(related);
        news.map(|text| format!("{NEWS_PREFIX} {text}")).collect()
    }
}
