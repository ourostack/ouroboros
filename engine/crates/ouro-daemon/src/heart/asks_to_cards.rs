//! Older versions kept what people asked for, and what the agent promised, as `obligations`
//! records that every turn showed. Those live on desk cards now. This puts each old one on a card,
//! once, and again only if an older version has changed it since. What is left to do goes before the
//! first turn, so that turn sees it. What is over, and the commit, can take minutes on a busy
//! machine, so they go once the engine is open. The receipt says which records are on a card, as of
//! which change, and when it is all done. The records stay as they are, for `look_up` and
//! `ouro-v2 obligations`. Content-addressed placement receipts travel with the snapshots, so
//! rebuilding the local database cannot bring back a card its owner has since deleted.

use super::cards::{Card, card_field, card_files, find_card};
use super::git::{address, git_in, run_until};
use crate::Daemon;
use crate::friend_context::FriendRoster;
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, Record, lifecycle_open};
use ouro_arc::{bundle_db_path, closed_ms, created_ms, format_iso8601_utc, record_time_ms};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_mind::bundle::DeskRoots;
use ouro_mind::now::gist;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const RECEIPT: &str = "old-asks-on-cards";
const TRACK: &str = "earlier-asks";
const LOG: &str = "log.md";
const ENDED: &str = "How it ended";
const TOLD: &str = "Told them";
const CAME_OF_IT: &str = "What came of it";
/// The step that is only to tell them. Desk's starter knows it by this name and opens no worker.
pub(super) const TELL: &str = "tell-the-person";
/// Why a part that another card has isn't to be started from this one.
pub(super) const NOT_HERE: &str = "do it there, not here";
const HEADER: &str = "| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n";
/// Desk's row names go up to this.
const NAME_CHARS: usize = 40;
// 60 s: Slugger 2027-01-01, for a Git step the agent's start waits for; guess, above the 20 s that a
// few of them took on a Mac with a load of 80
const START_LIMIT: Duration = Duration::from_secs(60);
// 10 min: Slugger 2027-01-01, for a Git step nothing waits for, since one that never fits leaves its
// cards uncommitted; guess, above the 2 min that a whole commit took on a busy Mac
const COMMIT_LIMIT: Duration = Duration::from_secs(600);

/// The files an unfinished try was writing: each one's desk, its path there, the text's hash and the
/// path it was moved from, if it was. One that says anything else by now is its author's to commit,
/// old place and new.
type Written = BTreeSet<Item>;
type Item = (PathBuf, PathBuf, String, Option<PathBuf>);

impl Daemon {
    /// Moves what older versions kept as promises to where it is read now, and puts those with
    /// something left to do on cards. Says how many records changed tables. The rest is for
    /// [`Self::finish_old_asks`], and the next try goes on from an error.
    pub fn put_old_asks_on_cards(&self) -> usize {
        if !bundle_db_path(self.bundle().root()).exists() {
            return 0;
        }
        let arc = self.arc_store().map_err(|e| e.to_string());
        let folded = arc.and_then(|arc| {
            let folded = arc.fold_old_promises().map_err(|e| e.to_string())?;
            Ok((arc, folded))
        });
        let (arc, folded) = match folded {
            Ok(done) => done,
            Err(why) => {
                self.say_old_asks("old_promises_not_moved", Err(why));
                return 0;
            }
        };
        if folded > 0 {
            self.mark_snapshots_dirty();
        }
        if let Some(_one) = OneAtATime::take(&self.old_asks_going) {
            match self.old_asks(&arc, |import| import.start()) {
                Ok(0) => {}
                Ok(asks) => self.say_old_asks("open_old_asks_on_cards", Ok(asks)),
                Err(why) => self.say_old_asks("old_asks_not_on_cards", Err(why)),
            }
        }
        folded
    }

    /// Puts the other old asks on cards and commits them all, on a thread of its own. None when
    /// that is going on already.
    pub fn finish_old_asks(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let one = OneAtATime::take(&self.old_asks_going)?;
        let daemon = Arc::clone(self);
        let work = move || {
            let _one = one;
            if !bundle_db_path(daemon.bundle().root()).exists() {
                return;
            }
            let arc = daemon.arc_store().map_err(|e| e.to_string());
            match arc.and_then(|arc| daemon.old_asks(&arc, |import| import.finish())) {
                Ok(None) => {}
                Ok(Some(asks)) => daemon.say_old_asks("old_asks_on_cards", Ok(asks)),
                Err(why) => daemon.say_old_asks("old_asks_not_on_cards", Err(why)),
            }
        };
        let thread = std::thread::Builder::new().name("ouro-old-asks".into());
        thread.spawn(work).ok()
    }

    fn old_asks<T>(&self, arc: &ArcStore, work: impl Fn(&Import) -> T) -> T {
        work(&Import {
            arc,
            bundle: self.bundle().root(),
            agent: &self.bundle().agent.name,
            redactor: self.redactor(),
            now_ms: self.clock().now_ms(),
            commit_limit: COMMIT_LIMIT,
        })
    }

    fn say_old_asks(&self, name: &str, asks: Result<usize, String>) {
        let event = |level| TelemetryEvent::new("scheduler", name, level, self.clock().now_ms());
        self.telemetry_sink().emit(match asks {
            Ok(asks) => event(Level::Info).attr("asks", asks as u64),
            Err(why) => event(Level::Warn).attr("error", why),
        });
    }
}

/// Holds a flag until it is dropped.
struct OneAtATime(Arc<AtomicBool>);

impl OneAtATime {
    fn take(going: &Arc<AtomicBool>) -> Option<Self> {
        (!going.swap(true, Ordering::SeqCst)).then(|| Self(Arc::clone(going)))
    }
}

impl Drop for OneAtATime {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A record by its table and id, and which change of it.
type Asked = (String, u64);

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Placement {
    record: String,
    sha256: String,
    at: Option<u64>,
}

/// How far earlier tries got, as the receipt keeps it.
struct SoFar {
    files: Written,
    /// The records that are on a card, each as it was then. A card is in use from then on, so its
    /// ask is put nowhere again, whatever became of the card, unless the record changes.
    on: BTreeMap<String, u64>,
    /// How many asks the cards took.
    asks: usize,
    /// How many kept ones don't say whether anyone was told.
    told_unknown: Value,
    /// Whether every record is on a card, so only the commit is left. 2.0.775 goes by it.
    placed: bool,
}

impl SoFar {
    fn keep(&self, arc: &ArcStore) -> Result<(), String> {
        let mut receipt = json!({
            "done": false, "files": self.files, "on": self.on, "asks": self.asks,
            "told_unknown": self.told_unknown,
        });
        if self.placed {
            receipt["placed"] = self.asks.into();
        }
        keep(arc, receipt)
    }
}

/// A file to write, as it was read and as it will be.
struct Page {
    desk: PathBuf,
    before: String,
    after: String,
    /// It is a card of an ask's own, or their track, so its folder may have to be made.
    own: bool,
    /// The records it takes.
    asks: Vec<Asked>,
    /// Where an archived card with something left to do goes back to.
    live: Option<PathBuf>,
}

impl Page {
    fn new(desk: &Path, before: String) -> Self {
        Self {
            desk: desk.into(),
            after: before.clone(),
            before,
            own: false,
            asks: Vec::new(),
            live: None,
        }
    }
}

struct Import<'a> {
    arc: &'a ArcStore,
    bundle: &'a Path,
    agent: &'a str,
    redactor: Arc<SecretRedactor>,
    now_ms: u64,
    /// How long each Git step of the commit may take.
    commit_limit: Duration,
}

impl Import<'_> {
    /// Puts each old ask with something left to do on a card, and says how many. It commits nothing.
    fn start(&self) -> Result<usize, String> {
        match self.so_far()? {
            Some(mut so_far) => {
                let before = so_far.asks;
                self.place(true, &mut so_far)?;
                Ok(so_far.asks - before)
            }
            None => Ok(0),
        }
    }

    /// Puts every other old ask on a card, commits them all, and says how many there were, or `None`
    /// when there was nothing to do: it was done before, or the agent has no desk yet. An error
    /// leaves what is written, and the next try goes on from there.
    fn finish(&self) -> Result<Option<usize>, String> {
        let Some(mut so_far) = self.so_far()? else {
            return Ok(None);
        };
        let placed = self.place(true, &mut so_far);
        let placed = placed.and(self.place(false, &mut so_far));
        if placed.is_ok() {
            so_far.placed = true;
            so_far.keep(self.arc)?;
        }
        let mut by_desk: BTreeMap<&Path, Vec<&Item>> = BTreeMap::new();
        for file in &so_far.files {
            by_desk.entry(&file.0).or_default().push(file);
        }
        let commits = by_desk.into_iter();
        let commits: Vec<_> = commits
            .map(|(desk, files)| commit(desk, &files, self.agent, self.commit_limit))
            .collect();
        placed?;
        commits.into_iter().collect::<Result<(), _>>()?;
        let done = json!({
            "done": true, "at": format_iso8601_utc(self.now_ms), "on": so_far.on, "asks": so_far.asks,
            "told_unknown": so_far.told_unknown,
        });
        keep(self.arc, done)?;
        Ok(Some(so_far.asks))
    }

    /// None when every record is done as it is now, or there is no desk to put them on.
    fn so_far(&self) -> Result<Option<SoFar>, String> {
        let receipt = self.arc.migration_receipt(RECEIPT);
        let receipt = receipt.map_err(|e| e.to_string())?.unwrap_or_default();
        if !self.bundle.join("desk").is_dir() {
            return Ok(None);
        }
        let done = receipt["done"] == true;
        let asks = receipt["placed"].as_u64();
        let asks = asks.or_else(|| receipt["asks"].as_u64());
        let on: Option<BTreeMap<String, u64>> = serde_json::from_value(receipt["on"].clone()).ok();
        let records = self.records()?;
        let files: Option<Written> = serde_json::from_value(receipt["files"].clone()).ok();
        let files = files.unwrap_or_default();
        let at = created_ms(&json!({"createdAt": receipt["at"]}));
        let mut on = match on {
            Some(on) => on,
            // 2.0.775 kept no such list: it had put on cards what was there by then.
            None if at.is_some() => {
                let since = |body: &Value| {
                    let times = [closed_ms(body), record_time_ms(body), created_ms(body)];
                    times.into_iter().max().flatten() > at
                };
                let had = records.iter().filter(|(_, _, r)| !since(&r.body));
                had.map(|(asked, ..)| asked.clone()).collect()
            }
            None if receipt["files"].is_array() => {
                self.left_on_cards(&files, asks.is_some(), &records)?
            }
            None => BTreeMap::new(),
        };
        self.remember(&on, &records)?;
        for (asked, _, record) in &records {
            if self.placed(record, &asked.0)? {
                on.insert(asked.0.clone(), asked.1);
            }
        }
        let had = |(asked, ..): &(Asked, _, _)| on.get(&asked.0) == Some(&asked.1);
        if done && records.iter().all(had) {
            return Ok(None);
        }
        Ok(Some(SoFar {
            files,
            on,
            asks: asks.unwrap_or_default() as usize,
            told_unknown: receipt["told_unknown"].clone(),
            placed: false,
        }))
    }

    /// The records that 2.0.775 had put on cards when it was stopped before it said when: a card says
    /// so of an open one, or, once all of `files` were written, the record's own has gone since. What
    /// became of those is their owner's.
    fn left_on_cards(
        &self,
        files: &Written,
        all_written: bool,
        records: &[(Asked, &'static str, Record)],
    ) -> Result<BTreeMap<String, u64>, String> {
        let cards = cards_on(&self.desks()?);
        let texts = cards.iter().flat_map(|seen| [&seen.card.text, &seen.log]);
        let lines = texts.flat_map(|text| text.lines());
        let named: HashSet<&str> = lines.filter_map(old_record).collect();
        let gone = files.iter().filter(|_| all_written);
        let gone = gone.filter(|file| !file.0.join(&file.1).exists());
        let gone = gone.filter_map(|file| file.1.parent()?.file_name()?.to_str());
        let gone: HashSet<&str> = gone.filter_map(|name| name.rsplit('-').next()).collect();
        let on =
            records.iter().filter(
                |((key, _), kind, record)| match named.contains(&*record.id) {
                    true => lifecycle_open(kind, &record.body) != Some(false),
                    false => gone.contains(&*mark(key)),
                },
            );
        Ok(on.map(|(asked, ..)| asked.clone()).collect())
    }

    fn desks(&self) -> Result<DeskRoots, String> {
        let desks = DeskRoots::read(self.bundle);
        match desks.partial {
            true => Err("agent.json, or a desk it names, can't be read".into()),
            false => Ok(desks),
        }
    }

    /// Every old record, with its table.
    fn records(&self) -> Result<Vec<(Asked, &'static str, Record)>, String> {
        let mut records = Vec::new();
        for kind in [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER] {
            for record in self.arc.list(kind).map_err(|e| e.to_string())? {
                let asked = (format!("{kind}/{}", record.id), record.generation);
                records.push((asked, kind, record));
            }
        }
        Ok(records)
    }

    fn placement(&self, record: &Record, key: &str) -> Result<(PathBuf, Placement), String> {
        let body = serde_json::to_string(&record.body).map_err(|e| e.to_string())?;
        let digest = hash(body);
        let path = self
            .bundle
            .join("arc")
            .join(RECEIPT)
            .join(hash(key))
            .join(format!("{digest}.json"));
        let at = [
            record_time_ms(&record.body),
            created_ms(&record.body),
            closed_ms(&record.body),
        ]
        .into_iter()
        .max()
        .flatten();
        Ok((
            path,
            Placement {
                record: key.into(),
                sha256: digest,
                at,
            },
        ))
    }

    fn placed(&self, record: &Record, key: &str) -> Result<bool, String> {
        let (path, expected) = self.placement(record, key)?;
        let dir = path.parent().ok_or("old ask receipt has no folder")?;
        let files = match std::fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        let mut placed = false;
        for file in files {
            let file = file.map_err(|e| format!("{}: {e}", dir.display()))?.path();
            if file.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let text =
                std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let value: Placement =
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
            if value.record != key
                || file.file_stem().and_then(|s| s.to_str()) != Some(&value.sha256)
                || file == path && value != expected
            {
                return Err(format!("{} does not match its old ask", file.display()));
            }
            placed |= file == path
                || expected
                    .at
                    .zip(value.at)
                    .is_some_and(|(ours, known)| ours < known);
        }
        Ok(placed)
    }

    /// Only successfully placed versions are acknowledged. Generations belong to one database;
    /// the content hash also identifies that version after a rebuild or an edit followed by undo.
    fn remember(
        &self,
        on: &BTreeMap<String, u64>,
        records: &[(Asked, &'static str, Record)],
    ) -> Result<(), String> {
        for ((key, generation), _, record) in records {
            if on.get(key) != Some(generation) || self.placed(record, key)? {
                continue;
            }
            let (path, value) = self.placement(record, key)?;
            let dir = path.parent().ok_or("old ask receipt has no folder")?;
            let failed = |e| format!("{}: {e}", path.display());
            std::fs::create_dir_all(dir).map_err(failed)?;
            // Windows atomic publishing needs the canonical verbatim path for a deep bundle.
            let dir = std::fs::canonicalize(dir).map_err(failed)?;
            let target = dir.join(path.file_name().ok_or("old ask receipt has no file name")?);
            let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(failed)?;
            file.write_all(
                serde_json::to_string(&value)
                    .map_err(|e| e.to_string())?
                    .as_bytes(),
            )
            .map_err(failed)?;
            match file.persist_noclobber(&target) {
                Ok(_) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !self.placed(record, key)? {
                        return Err(format!(
                            "{} disappeared while being written",
                            path.display()
                        ));
                    }
                }
                Err(e) => return Err(failed(e.error)),
            }
        }
        Ok(())
    }
}

fn keep(arc: &ArcStore, receipt: Value) -> Result<(), String> {
    let kept = arc.put_migration_receipt(RECEIPT, &receipt);
    kept.map_err(|e| e.to_string())
}

/// A card, with the text of the log beside it.
struct Seen {
    card: Card,
    log: String,
}

impl Seen {
    /// What of it says that `ask` is there. An open one is only seen on the card.
    fn said(&self, ask: &Ask) -> Cow<'_, str> {
        if ask.to_do() || self.log.is_empty() {
            return Cow::Borrowed(&self.card.text);
        }
        Cow::Owned(format!("{}\n\n{}", self.card.text, self.log))
    }
}

/// Reads a card as it will be once `pages` are written.
fn now(pages: &BTreeMap<PathBuf, Page>) -> impl Fn(&Card) -> String {
    |card| {
        let page = pages.get(&card.file);
        page.map_or(&card.text, |page| &page.after).clone()
    }
}

/// Every card on `desks`, those in use first.
fn cards_on(desks: &DeskRoots) -> Vec<Seen> {
    let mut cards = Vec::new();
    for (_, desk) in &desks.roots {
        for file in card_files(desk) {
            if let Ok(text) = std::fs::read_to_string(&file) {
                let mut folders = file.strip_prefix(desk).unwrap_or(&file).iter();
                let log = std::fs::read_to_string(file.with_file_name(LOG));
                let card = Card {
                    archived: folders.any(|f| f == "_archive"),
                    desk: desk.clone(),
                    file,
                    text,
                };
                let log = log.unwrap_or_default();
                cards.push(Seen { card, log });
            }
        }
    }
    cards.sort_by_key(|seen| seen.card.archived);
    cards
}

/// Which of `cards` may name each of `ids`. Every word is looked at once: a desk can hold tens of
/// megabytes, too much to go through for each record.
fn naming<'a>(cards: &[Seen], ids: &HashSet<&'a str>) -> HashMap<&'a str, BTreeSet<usize>> {
    let joins = |c: char| c.is_alphanumeric() || "-_".contains(c);
    let (words, odd): (Vec<&'a str>, Vec<&'a str>) =
        ids.iter().copied().partition(|id| id.chars().all(joins));
    let words: HashSet<&'a str> = words.into_iter().collect();
    let mut found: HashMap<&'a str, BTreeSet<usize>> = HashMap::new();
    for (n, seen) in cards.iter().enumerate() {
        for text in [&seen.card.text, &seen.log] {
            let named = text
                .split(|c| !joins(c))
                .filter_map(|word| words.get(word).copied());
            let odd = odd.iter().copied().filter(|id| text.contains(*id));
            for id in named.chain(odd) {
                found.entry(id).or_default().insert(n);
            }
        }
    }
    found
}

impl Import<'_> {
    /// Writes the cards for the records with something `left` to do, or for those with nothing, and
    /// keeps in the receipt what it is about to write and then what it wrote. A card that can't be
    /// written costs only its own asks, which the next try takes.
    fn place(&self, left: bool, so_far: &mut SoFar) -> Result<(), String> {
        let mut records = self.records()?;
        for (asked, _, record) in &records {
            if self.placed(record, &asked.0)? {
                so_far.on.insert(asked.0.clone(), asked.1);
            }
        }
        let unknown = records.iter().filter(|(_, _, Record { body, .. })| {
            body["status"] == "kept" && body.get("told").is_none()
        });
        so_far.told_unknown = unknown.count().into();
        let over = records.iter().filter(|(_, kind, r)| !to_do(kind, &r.body));
        let over: HashSet<String> = over.map(|(_, _, r)| r.id.clone()).collect();
        records.retain(|((key, change), kind, record)| {
            to_do(kind, &record.body) == left && so_far.on.get(key) != Some(change)
        });
        if records.is_empty() {
            return Ok(());
        }
        let cards = cards_on(&self.desks()?);
        let ids = records.iter().map(|(_, _, record)| record.id.as_str());
        let naming = naming(&cards, &ids.collect());
        let friends = FriendRoster::load(self.bundle);
        let own = self.bundle.join("desk");
        let mut pages: BTreeMap<PathBuf, Page> = BTreeMap::new();
        for (asked, kind, record) in &records {
            let mut ask = Ask::read(kind, record, &friends, &self.redactor, self.now_ms);
            let named = naming.get(record.id.as_str()).into_iter().flatten();
            let named = named.map(|n| &cards[*n]);
            // Another copy of this agent had it closed, or had told them, and wrote that down.
            let label = if ask.open { ENDED } else { TOLD };
            let known = |seen: &Seen| {
                [&seen.card.text, &seen.log]
                    .iter()
                    .any(|t| wrote(t, &ask.id, label))
            };
            if ask.to_do() && named.clone().any(known) {
                so_far.on.extend([asked.clone()]);
                continue;
            }
            // A card can name a record in passing, so its id alone doesn't say that its ask is there.
            let named: Vec<&Seen> = named
                .filter(|seen| has_id(&seen.said(&ask), &record.id))
                .collect();
            // Another copy of this agent had it open, and wrote its steps down as still to do.
            let mut settles = false;
            for Seen { card, .. } in named.iter().filter(|seen| !ask.open && !seen.card.archived) {
                let text = pages.get(&card.file).map_or(&card.text, |page| &page.after);
                let settled = ask.settled(text, card, &over);
                if settled != *text {
                    settles = true;
                    let page = pages.entry(card.file.clone());
                    let page = page.or_insert_with(|| Page::new(&card.desk, card.text.clone()));
                    page.after = settled;
                    page.asks.push(asked.clone());
                }
            }
            let on = named.iter().filter(|seen| ask.is_on(&seen.said(&ask)));
            let on: Vec<&Card> = on.map(|seen| &seen.card).collect();
            if !on.is_empty() {
                // Nobody looks at a finished card, and it doesn't say that they were told.
                let done = |card: &&Card| card_field(&card.text, "status") == "done";
                let unseen = ask.open && on.iter().all(done);
                if unseen {
                    ask.only_to_tell(&on[0].text);
                }
                if !unseen || named.iter().any(|seen| !ask.to_tell(&seen.card.text)) {
                    // One whose steps are yet to be settled is there once that is written.
                    if !settles {
                        so_far.on.extend([asked.clone()]);
                    }
                    continue;
                }
            }
            let kept = ask.kept_by.as_deref().and_then(|by| {
                let id = by.split('#').next().unwrap_or(by);
                find_card(self.bundle, id)
            });
            let takes = |card: &&Card| match card_field(&card.text, "status").as_str() {
                "cancelled" => false,
                "done" if ask.open && !ask.untold => false,
                _ => !ask.to_do() || !card.archived || (ask.untold && live_file(card).is_some()),
            };
            // The one that got the step to tell them has the ask, whatever became of it since.
            let got = |card: &&Card| ask.untold && !ask.to_tell(&card.text);
            let names = || named.iter().map(|seen| &seen.card);
            let on = names().find(got);
            if let Some(card) = on.or_else(|| kept.iter().chain(names()).find(takes)) {
                if let Some(seen) = named.iter().find(|seen| seen.card.file == card.file) {
                    let said = seen.said(&ask);
                    ask.leave_out_what_is_on(&said);
                }
                // A card is read all the time, so what is over goes in the log beside it.
                let (file, text) = if ask.to_do() {
                    (card.file.clone(), card.text.clone())
                } else {
                    let log = card.file.with_file_name(LOG);
                    let text = std::fs::read_to_string(&log).unwrap_or_default();
                    (log, text)
                };
                ask.look_elsewhere(&card.file, now(&pages), self.bundle);
                let page = pages.entry(file);
                let page = page.or_insert_with(|| Page::new(&card.desk, text));
                page.asks.push(asked.clone());
                if !ask.to_do() {
                    page.after = ask.in_log(&page.after, card, &asked.0);
                    continue;
                }
                page.after = ask.onto(&page.after);
                if ask.to_tell(&card.text) {
                    page.after = reopened(&page.after);
                    if card.archived {
                        page.live = live_file(card);
                    }
                }
                continue;
            }
            ask.told = false;
            let track = own.join(TRACK);
            let folder = if ask.to_do() {
                track.clone()
            } else {
                track.join("_archive")
            };
            let file = folder.join(&ask.slug).join("task.md");
            if file.exists() {
                so_far.on.extend([asked.clone()]);
                continue;
            }
            ask.look_elsewhere(&file, now(&pages), self.bundle);
            let fresh = |after: String, asks: Vec<Asked>| Page {
                after,
                own: true,
                asks,
                ..Page::new(&own, String::new())
            };
            let about = track.join("track.md");
            if !about.exists() {
                let page = || fresh(track_page(), Vec::new());
                pages.entry(about).or_insert_with(page);
            }
            pages.insert(file, fresh(ask.page(), vec![asked.clone()]));
        }
        self.write_down(pages, so_far, &records)
    }

    fn write_down(
        &self,
        pages: BTreeMap<PathBuf, Page>,
        so_far: &mut SoFar,
        records: &[(Asked, &'static str, Record)],
    ) -> Result<(), String> {
        // What Git would commit of the files that are there, before this writes to them.
        let mut there: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
        for (file, page) in &pages {
            let whole = page.live.as_ref().and(file.parent()).unwrap_or(file);
            if let Ok(path) = whole.strip_prefix(&page.desk)
                && !page.before.is_empty()
            {
                there.entry(&page.desk).or_default().push(slashed(path));
            }
        }
        let edits: BTreeMap<&Path, _> = there
            .into_iter()
            .map(|(desk, paths)| (desk, changes(desk, &paths, START_LIMIT)))
            .collect();
        for (file, page) in &pages {
            let Ok(path) = file.strip_prefix(&page.desk) else {
                continue;
            };
            let edits = edits.get(page.desk.as_path());
            let desk = &page.desk;
            if let Some(live) = &page.live {
                if let Some(Ok(Some(edits))) = edits {
                    let files = moved(desk, path, live, &page.after, edits)?;
                    so_far.files.extend(files);
                }
                continue;
            }
            // A file with someone's edits in it, or one Git can't tell about, is theirs to commit
            // with this in it. One that says what an earlier try wrote isn't.
            let item = |text: &str| (desk.clone(), path.to_path_buf(), hash(text), None);
            let clean = match edits {
                Some(Ok(Some(edits))) => !edits.contains(&slashed(path)),
                Some(Err(_)) => false,
                Some(Ok(None)) | None => true,
            };
            if page.before.is_empty() || clean || so_far.files.contains(&item(&page.before)) {
                so_far.files.insert(item(&page.after));
            }
        }
        so_far.keep(self.arc)?;
        // One that goes on two files is on a card once both are written.
        let (mut took, mut missed) = (BTreeSet::new(), BTreeSet::new());
        let mut all = Ok(());
        for (file, page) in pages {
            let to = page.live.as_ref().unwrap_or(&file);
            let back = match page.live.as_ref().and(file.parent()).zip(to.parent()) {
                Some((from, to)) => {
                    std::fs::rename(from, to).map_err(|e| format!("{}: {e}", from.display()))
                }
                None => Ok(()),
            };
            match back.and_then(|()| write(to, &page.before, &page.after, page.own)) {
                Ok(()) => took.extend(page.asks),
                why => {
                    missed.extend(page.asks);
                    all = all.and(why);
                }
            }
        }
        let took: Vec<Asked> = took.difference(&missed).cloned().collect();
        let new = took.iter().filter(|(key, _)| !so_far.on.contains_key(key));
        so_far.asks += new.count();
        so_far.on.extend(took);
        so_far.keep(self.arc)?;
        self.remember(&so_far.on, records)?;
        all
    }
}

/// Where `card` is when it isn't in its track's archive. None when something is there already, or
/// the whole track is archived.
fn live_file(card: &Card) -> Option<PathBuf> {
    let folder = card.file.parent()?;
    let archive = folder.parent().filter(|dir| dir.ends_with("_archive"))?;
    let track = archive.parent().filter(|track| *track != card.desk)?;
    let live = track.join(folder.file_name()?);
    let whole = track.strip_prefix(&card.desk).ok()?.starts_with("_archive");
    (!whole && !live.exists()).then(|| live.join("task.md"))
}

/// What to commit once the folder of the card at `path` is where `live` says, with `after` in the
/// card: each file Git has there, gone from one place and in the other. One with edits is left to
/// its author.
fn moved(
    desk: &Path,
    path: &Path,
    live: &Path,
    after: &str,
    edits: &HashSet<String>,
) -> Result<Written, String> {
    let (Some(from), Some(to)) = (path.parent(), live.parent()) else {
        return Ok(Written::new());
    };
    let to = to.strip_prefix(desk).map_err(|e| e.to_string())?;
    let files = git(
        desk,
        &["ls-files", "-z", "--", &slashed(from)],
        None,
        START_LIMIT,
    )?;
    let mut written = Written::new();
    for file in files.split('\0').filter(|f| !f.is_empty()) {
        let old = Path::new(file);
        if edits.contains(file) {
            continue;
        }
        let Ok(name) = old.strip_prefix(from) else {
            continue;
        };
        let text = match old == path {
            true => after.into(),
            false => std::fs::read(desk.join(old)).unwrap_or_default(),
        };
        written.insert((desk.into(), to.join(name), hash(&text), Some(old.into())));
    }
    Ok(written)
}

/// `card` in progress again if it was done, as Desk writes one it reopens.
fn reopened(card: &str) -> String {
    if card_field(card, "status") != "done" {
        return card.into();
    }
    let (mut top, mut dropped) = (true, false);
    let lines = card.split_inclusive('\n').enumerate().map(|(n, line)| {
        top &= n == 0 || line.trim_end() != "---";
        if !top || n == 0 {
            return line.to_string();
        }
        if !line.starts_with([' ', '-']) {
            dropped = line.starts_with("evidence:") || line.starts_with("signoff:");
        }
        let key = ["status:", "  reached:"];
        match key.into_iter().find(|key| line.starts_with(key)) {
            _ if dropped => String::new(),
            Some(key) => format!("{key} processing{}", line_end(line)),
            None => line.into(),
        }
    });
    lines.collect()
}

fn hash(text: impl AsRef<[u8]>) -> String {
    let digest = Sha256::digest(text);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The letters and digits of `text`, and where in them a word starts or ends.
fn bare(text: &str) -> (String, BTreeSet<usize>) {
    let (mut kept, mut edges) = (String::new(), BTreeSet::from([0]));
    for c in text.chars() {
        if c.is_alphanumeric() {
            kept.extend(c.to_lowercase());
        } else {
            edges.insert(kept.len());
        }
    }
    edges.insert(kept.len());
    (kept, edges)
}

/// Whether `card` says `words`, as whole words below its frontmatter. Cards wrap and punctuate them
/// anew, so only the letters and digits count.
fn says(card: &str, words: &str) -> bool {
    let below = card.strip_prefix("---").and_then(|c| c.split_once("\n---"));
    let card = below.map_or(card, |(_, body)| body);
    let (wanted, _) = bare(words);
    if wanted.is_empty() {
        return flat(card).contains(&flat(words));
    }
    let (said, edges) = bare(card);
    let mut starts = edges.iter().filter(|at| said[**at..].starts_with(&wanted));
    starts.any(|at| edges.contains(&(at + wanted.len())))
}

/// Whether `card` has `id` as a whole word. A short id can be an ordinary word, so one with no
/// digit counts only where it is marked as an id.
fn has_id(card: &str, id: &str) -> bool {
    let joins = |c: char| c.is_alphanumeric() || "-_".contains(c);
    card.match_indices(id).any(|(at, _)| {
        let (before, after) = (&card[..at], &card[at + id.len()..]);
        let whole = !before.ends_with(joins) && !after.starts_with(joins);
        let ticked = before.ends_with('`') && after.starts_with('`');
        let marked = ticked || before.ends_with("obligation:");
        whole && (marked || id.bytes().any(|b| b.is_ascii_digit()))
    })
}

/// Whether `text` says `label` of the record `id`, as [`Ask::telling`] does.
fn wrote(text: &str, id: &str, label: &str) -> bool {
    let own = format!("- Old record: `{id}`");
    let label = format!("- {label}: ");
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim_end() == own);
    at.into_iter().any(|(at, _)| {
        let said = lines[..at]
            .iter()
            .rev()
            .take_while(|line| line.starts_with("- "));
        said.into_iter().any(|line| line.starts_with(&label))
    })
}

/// The mark in the name of an ask's own card. The same record gets the same card on each of the
/// agent's machines.
fn mark(key: &str) -> String {
    let mut mark = hash(key);
    // unseen: a hash, for the card's file name
    mark.truncate(6);
    mark
}

/// The record that `line` says an ask came from, as [`Ask::telling`] does.
fn old_record(line: &str) -> Option<&str> {
    line.strip_prefix("- Old record: `")?
        .trim_end()
        .strip_suffix('`')
}

/// The records that the step to tell them on `card` is for.
fn to_be_told(card: &str) -> HashSet<&str> {
    let (mut id, mut found) = (None, HashSet::new());
    for line in card.lines() {
        if let Some(said) = old_record(line) {
            id = Some(said);
        } else if line.starts_with(&format!("- `{TELL}`: ")) {
            found.extend(id);
        }
    }
    found
}

struct Part {
    row: String,
    words: String,
    state: &'static str,
    evidence: String,
    /// The card that has this part, and its row there.
    kept_on: Option<(String, String)>,
}

impl Part {
    fn is_on(&self, card: &str) -> bool {
        says(card, &self.words) && (self.state != "delivered" || says(card, &self.evidence))
    }
}

/// It was kept, and the person hasn't been told. Closing one as kept wrote `false` here until a
/// message that told them was named.
fn untold(kind: &str, body: &Value) -> bool {
    lifecycle_open(kind, body) == Some(false) && body["status"] == "kept" && body["told"] == false
}

/// Whether something is left to do for a record.
fn to_do(kind: &str, body: &Value) -> bool {
    lifecycle_open(kind, body) != Some(false) || untold(kind, body)
}

/// An old record, as a card says it.
struct Ask {
    id: String,
    slug: String,
    title: String,
    words: String,
    /// The card it goes on has the words already.
    told: bool,
    promised: Option<String>,
    who: Option<String>,
    open: bool,
    /// It was kept, and the person hasn't been told.
    untold: bool,
    created: String,
    updated: String,
    /// Whether its record says when `updated` was.
    dated: bool,
    /// What else it says, each with a label.
    more: Vec<(&'static str, String)>,
    outcome: String,
    kept_by: Option<String>,
    parts: Vec<Part>,
}

impl Ask {
    fn read(
        kind: &str,
        record: &Record,
        friends: &FriendRoster,
        redactor: &SecretRedactor,
        now_ms: u64,
    ) -> Self {
        let body = &record.body;
        let text = |key: &str| {
            let said = body[key].as_str().map(str::trim).filter(|s| !s.is_empty());
            said.map(|s| redactor.redact(s))
        };
        let promised = ["content", "delegatedContent", "title", "summary"]
            .into_iter()
            .find_map(text);
        let words = text("words")
            .or_else(|| promised.clone())
            .unwrap_or_else(|| match body.as_str() {
                Some(said) => redactor.redact(said),
                None => redactor.redact(&body.to_string()),
            });
        let open = lifecycle_open(kind, body) != Some(false);
        let updated = closed_ms(body).or_else(|| record_time_ms(body));
        let created = created_ms(body).or_else(|| record_time_ms(body));
        let created = created.or(updated).unwrap_or(now_ms);
        let dated = updated.is_some();
        let updated = updated.unwrap_or(created).max(created);
        let mut more = Vec::new();
        for (label, key) in [
            ("Due", "dueAt"),
            ("Look again after", "nudgeAfter"),
            ("Kept by", "keptBy"),
            ("Last note", "latestNote"),
            ("Notes", "notes"),
            (CAME_OF_IT, "resolution"),
            (TOLD, "told"),
        ] {
            let what = match &body[key] {
                Value::Null | Value::Bool(false) => continue,
                Value::String(what) => redactor.redact(what),
                what => redactor.redact(&what.to_string()),
            };
            if !what.trim().is_empty() {
                more.push((label, what));
            }
        }
        let kept_by = text("keptBy");
        let mut parts: Vec<Part> = Vec::new();
        for (n, step) in body["steps"].as_array().into_iter().flatten().enumerate() {
            let words = step["step"].as_str().or_else(|| step.as_str());
            let words = redactor.redact(words.unwrap_or_default());
            let done = step["done"].as_str().map(|done| redactor.redact(done));
            let on = step["keptBy"].as_str().and_then(|by| by.split_once('#'));
            let row = match on {
                Some((_, row)) if is_row(row) => row.into(),
                _ => name(&words).unwrap_or_else(|| format!("part-{}", n + 1)),
            };
            let mut fresh = row.clone();
            let mut again = 2;
            while fresh == TELL || parts.iter().any(|p| p.row == fresh) {
                let end = format!("-{again}");
                let head = &row[..row.len().min(NAME_CHARS - end.len())];
                fresh = format!("{}{end}", head.trim_end_matches('-'));
                again += 1;
            }
            let (state, evidence) = match done {
                Some(done) => ("delivered", done),
                None if open => ("pending", String::new()),
                None => ("dropped", "Not finished when this was closed".into()),
            };
            parts.push(Part {
                row: fresh,
                words,
                state,
                evidence,
                kept_on: on.map(|(by, row)| (by.into(), row.into())),
            });
        }
        let mark = mark(&format!("{kind}/{}", record.id));
        let who = body["origin"]["friendId"].as_str();
        let who = who.map(|id| friends.identity_for_turn(id).display_name().to_string());
        let untold = untold(kind, body);
        let mut ask = Self {
            id: record.id.clone(),
            slug: format!("{}-{mark}", name(&words).unwrap_or_else(|| "ask".into())),
            title: gist(&words),
            told: false,
            promised: promised.filter(|p| *p != words),
            words,
            who,
            open,
            untold: false,
            created: stamp(created),
            updated: stamp(updated),
            dated,
            more,
            outcome: text("status").unwrap_or_else(|| "closed".into()),
            kept_by,
            parts,
        };
        if untold {
            ask.owe_telling();
        }
        ask
    }

    /// Adds the step to tell them.
    fn owe_telling(&mut self) {
        self.untold = true;
        let who = self.who.as_deref().unwrap_or("them");
        self.parts.push(Part {
            row: TELL.into(),
            words: format!("Tell {who} what came of \"{}\"", gist(&self.words)),
            state: "pending",
            evidence: "The work is done, so don't do it again; if you have told them since, \
                       this is done too. Only telling is left: no worker, the chat that talks \
                       to them does it."
                .into(),
            kept_on: None,
        });
    }

    /// Before this goes in `file`: what became of each part that another card has, as `read` finds
    /// that card now. Nothing keeps the two in step afterwards.
    fn look_elsewhere(&mut self, file: &Path, read: impl Fn(&Card) -> String, bundle: &Path) {
        for part in &mut self.parts {
            let Some((id, row)) = &part.kept_on else {
                continue;
            };
            let card = find_card(bundle, id);
            if card.as_ref().is_some_and(|card| card.file == file) {
                part.kept_on = None;
                continue;
            }
            if part.state != "pending" {
                continue;
            }
            let over = |text: &str| ["done", "cancelled"].contains(&&*card_field(text, "status"));
            let found = card.and_then(|card| {
                let text = read(&card);
                let found = there(&text.lines().collect::<Vec<_>>(), row)?;
                Some((found, over(&text)))
            });
            let at = format!("tep `{row}` on `{id}`");
            (part.state, part.evidence) = match found {
                Some(((state, _), _)) if state == "delivered" => ("delivered", format!("S{at}")),
                Some(((state, _), _)) if state == "dropped" => ("dropped", format!("S{at}")),
                Some(((_, evidence), false)) => {
                    // Said first: as its last words, Desk would start this one too once it's over.
                    let wait = wait(&evidence).map(|wait| format!("{wait}. "));
                    let wait = wait.unwrap_or_default();
                    ("blocked", format!("{wait}S{at}: {NOT_HERE}"))
                }
                _ => {
                    let was = format!("It was to be s{at}, so look there first");
                    ("pending", was)
                }
            };
            part.kept_on = None;
        }
    }

    /// The finished `card` has it whole, so telling them is all that is left of it.
    fn only_to_tell(&mut self, card: &str) {
        self.leave_out_what_is_on(card);
        self.owe_telling();
    }

    /// The text of `card` with the steps this closed ask still has pending there as they ended. On a
    /// card that isn't only about it, a step it never finished may be somebody's work, and stays. The
    /// step to tell them ends once every record it is for is `over`.
    fn settled(&self, text: &str, card: &Card, over: &HashSet<String>) -> String {
        let own = card
            .file
            .parent()
            .is_some_and(|dir| dir.ends_with(&self.slug));
        let ended = |part: &&Part| part.state == "delivered" || own && part.state == "dropped";
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let Some(table) = table(&lines).filter(|_| says(text, &self.words)) else {
            return text.into();
        };
        let to_tell = to_be_told(text);
        let told = to_tell.contains(&*self.id) && to_tell.iter().all(|id| over.contains(*id));
        let told = told.then(|| {
            let told = self.more.iter().find(|(label, _)| *label == TOLD);
            let evidence = match told {
                Some((_, what)) => format!("{TOLD}: {what}"),
                None => format!("{ENDED}: {}", self.ending()),
            };
            Part {
                row: TELL.into(),
                words: String::new(),
                state: "delivered",
                evidence,
                kept_on: None,
            }
        });
        let lines = lines.iter().enumerate().map(|(n, line)| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let open = match cells.get(4) {
                Some(&"pending") => true,
                Some(&"blocked") => line.contains(NOT_HERE),
                _ => false,
            };
            let pending = table.contains(&n) && open;
            let parts = self.parts.iter().chain(&told);
            let parts = parts.filter(ended).filter(|_| pending);
            match parts.into_iter().find(|part| part.row == cells[1]) {
                Some(part) => {
                    let (depends, repo) = (cells[2], cells[3]);
                    let said =
                        row(part).replacen("| — | — |", &format!("| {depends} | {repo} |"), 1);
                    said.replace('\n', line_end(line))
                }
                None => line.to_string(),
            }
        });
        lines.collect()
    }

    /// [`to_do`], as it was read.
    fn to_do(&self) -> bool {
        self.open || self.untold
    }

    /// Whether `card` has yet to get the step to tell them. One that got it may be told by now.
    fn to_tell(&self, card: &str) -> bool {
        let mut parts = self.parts.iter().filter(|part| part.row == TELL);
        parts.any(|part| !has_id(card, &self.id) || !part.is_on(card))
    }

    /// Whether `card` has its words, every part, what came of it and that it is over.
    fn is_on(&self, card: &str) -> bool {
        let mut came = self.more.iter().filter(|(label, _)| *label == CAME_OF_IT);
        says(card, &self.words)
            && self.parts.iter().all(|part| part.is_on(card))
            && came.all(|(_, what)| says(card, what))
            && (self.open
                || ["done", "cancelled"].contains(&card_field(card, "status").as_str())
                || says(card, &self.ending()))
    }

    fn ending(&self) -> String {
        let at = if self.dated {
            &self.updated
        } else {
            "time not recorded"
        };
        format!("{}, {at}", self.outcome)
    }

    fn leave_out_what_is_on(&mut self, card: &str) {
        self.told = says(card, &self.words);
        self.parts.retain(|part| !part.is_on(card));
    }

    /// A card of its own.
    fn page(&self) -> String {
        let (created, updated) = (quoted(&self.created), quoted(&self.updated));
        let who = self.who.as_deref();
        let who = who.map(|who| format!("requester: {}\n", quoted(who)));
        let (status, flow) = if self.to_do() {
            let flow = "  rev: 0\n  reached: processing\n  first_validating_at: null\n  \
                        first_delivered_at: null\n  delivered_at: null\n  deliveries: 0\n";
            ("processing", flow.to_string())
        } else {
            let flow = format!(
                "  rev: 1\n  reached: done\n  first_validating_at: {updated}\n  \
                 first_delivered_at: {updated}\n  delivered_at: {updated}\n  deliveries: 1\n"
            );
            ("done", flow)
        };
        let rows: String = self.parts.iter().map(row).collect();
        let steps = match rows.as_str() {
            "" => String::new(),
            rows => format!("## Steps\n\n{HEADER}{rows}\n"),
        };
        format!(
            "---\nschema_version: 1\ntitle: {}\nstatus: {status}\ncreated: {created}\n\
             updated: {updated}\ntrack: {TRACK}\n{}flow:\n  since: created\n{flow}---\n\n{steps}\
             ## The ask\n\n{}",
            quoted(&self.title),
            who.unwrap_or_default(),
            self.telling(),
        )
    }

    /// `card` with this ask in it.
    fn onto(&self, card: &str) -> String {
        let end = line_end(card);
        // Asks on one card share the step to tell them, so one told earlier is to do again.
        let told = format!("| {TELL} |");
        let again = self.to_tell(card);
        let told = |l: &&str| again && l.starts_with(&told);
        let card: String = card.split_inclusive('\n').filter(|l| !told(l)).collect();
        let card = with_rows(&card, &self.parts);
        let added = format!("\n\n## Asked earlier: {}\n\n{}", self.title, self.telling());
        format!("{}{}", card.trim_end(), added.replace('\n', end))
    }

    /// `log` with this ask in it, as Desk writes an entry, by the date it ended: the log's last entry
    /// stays its newest. The same record makes the same entry on each of the agent's machines, so
    /// its time is in UTC.
    fn in_log(&self, log: &str, card: &Card, key: &str) -> String {
        let at = self.updated.replace('T', " ");
        let at = at.get(..16).unwrap_or(&at);
        let id = entry_id(key);
        // One whose ending was put right since has an entry already.
        let id = match log.contains(&id) {
            true => entry_id(&format!("{key} {}", self.ending())),
            false => id,
        };
        let telling = self.telling();
        let entry = format!(
            "## {at}\n\n<!-- desk-log-id: {id} -->\n\n**Asked earlier: {}**\n\n{}\n",
            self.title,
            telling.trim_end()
        );
        if log.is_empty() {
            let folders = card.file.strip_prefix(&card.desk).unwrap_or(&card.file);
            let folders = folders.parent().unwrap_or(folders).iter();
            let id: PathBuf = folders.filter(|f| *f != "_archive").collect();
            return format!(
                "# Log: {}\n\nAppend-only record for this task, oldest first: rulings, decisions \
                 and where the evidence is. Write entries with task_update's `log`.\n\n{entry}",
                slashed(&id)
            );
        }
        let (before, after) = log.split_at(where_newer(log, at));
        let end = line_end(log);
        let gap = match before {
            before if before.ends_with(&end.repeat(2)) => String::new(),
            before if before.ends_with('\n') => end.into(),
            _ => end.repeat(2),
        };
        let entry = entry.replace('\n', end);
        let next = if after.is_empty() { "" } else { end };
        format!("{before}{gap}{entry}{next}{after}")
    }

    fn telling(&self) -> String {
        let mut text = String::new();
        if !self.told {
            text = self.words.lines().map(|l| format!("> {l}\n")).collect();
            text.push('\n');
        }
        let mut say = |label: &str, what: &str| {
            text.push_str(&format!("- {label}: {}\n", flat(what)));
        };
        if let Some(who) = &self.who {
            say("Who", who);
        }
        say("When", &self.created);
        if let Some(promised) = &self.promised {
            say("What I said I'd do", promised);
        }
        for (label, what) in &self.more {
            say(label, what);
        }
        if !self.open {
            say(ENDED, &self.ending());
        }
        text.push_str(&format!("- Old record: `{}`\n", self.id));
        if !self.parts.is_empty() {
            text.push_str("\nThe parts, in the words they were written down in:\n\n");
        }
        for part in &self.parts {
            text.push_str(&format!("- `{}`: {}", part.row, flat(&part.words)));
            if let Some((card, row)) = &part.kept_on {
                text.push_str(&format!(" (also `{card}#{row}`)"));
            }
            if !part.evidence.is_empty() {
                text.push_str(&format!(". {}", flat(&part.evidence)));
            }
            text.push('\n');
        }
        text
    }
}

/// An entry's id in the form Desk gives one, always the same for `key`.
fn entry_id(key: &str) -> String {
    let id = hash(key);
    let id = [&id[..8], &id[8..12], &id[13..16], &id[17..20], &id[20..32]];
    format!("{}-{}-4{}-8{}-{}", id[0], id[1], id[2], id[3], id[4])
}

/// Where the entries at the end of `log` start that are newer than `at`, or its end.
fn where_newer(log: &str, at: &str) -> usize {
    let (mut fence, mut from, mut found) = (None, 0, Vec::new());
    for line in log.split_inclusive('\n') {
        let said = line.trim();
        let marks = ["```", "~~~"].into_iter();
        let mark = marks.clone().find(|mark| said.starts_with(mark));
        match (fence, mark) {
            (None, Some(mark)) => fence = Some(mark),
            (Some(open), Some(mark)) if open == mark => fence = None,
            _ => {}
        }
        let plain = |day: &str| day.replace(|c: char| c.is_ascii_digit(), "0");
        let dated = |day: &&str| ["0000-00-00", "0000-00-00 00:00"].contains(&&*plain(day));
        let day = line.strip_prefix("## ").map(str::trim_end);
        if let Some(day) = day.filter(dated).filter(|_| fence.is_none()) {
            found.push((from, day));
        }
        from += line.len();
    }
    let newer = found.iter().rev().take_while(|(_, day)| *day > at);
    newer.last().map_or(log.len(), |(from, _)| *from)
}

/// The track of the cards that are an ask's own. It is the same on each of the agent's machines,
/// so that Git can put together what two of them wrote.
fn track_page() -> String {
    let created = quoted("2027-01-01T00:00:00Z");
    format!(
        "---\nschema_version: 1\ntitle: Earlier asks\nstatus: active\n\
         scope: What people asked for and I promised before asks lived on cards; not anything new\n\
         created: {created}\nupdated: {created}\n---\n\n\
         An older version of Ouro kept these in a list of its own.\n"
    )
}

fn row(part: &Part) -> String {
    let evidence = match part.evidence.as_str() {
        "" => "—".into(),
        said => flat(said).replace('|', "\\|"),
    };
    format!("| {} | — | — | {} | {evidence} |\n", part.row, part.state)
}

fn line_end(card: &str) -> &'static str {
    if card.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Where the rows of a Steps table in Desk's own form are in `lines`.
fn table(lines: &[&str]) -> Option<std::ops::Range<usize>> {
    let titled = |l: &&str| l.trim().eq_ignore_ascii_case("## steps");
    let steps = lines.iter().position(titled)? + 1;
    let from = steps + lines[steps..].iter().position(|l| !l.trim().is_empty())?;
    let plain = lines[from].trim_end().replace(' ', "").to_lowercase();
    let rows = lines[from..].iter().take_while(|l| l.starts_with('|'));
    (plain == "|step|dependson|repo|state|evidence|").then(|| from..from + rows.count())
}

/// The state and evidence of the step `id` in the Steps table of a card's `lines`.
fn there(lines: &[&str], id: &str) -> Option<(String, String)> {
    lines[table(lines)?].iter().find_map(|line| {
        let mut cells = line.splitn(6, '|').skip(1).map(str::trim);
        let state = cells.next().filter(|row| *row == id).and(cells.nth(2))?;
        let evidence = cells.next()?.trim_end_matches('|').trim_end();
        Some((state.to_lowercase(), evidence.replace("\\|", "|")))
    })
}

/// What a step's `evidence` says it waits for, in the words Desk reads, or nothing.
fn wait(evidence: &str) -> Option<&str> {
    let lower = evidence.to_ascii_lowercase();
    let at = ["waits for ", "look again by"]
        .into_iter()
        .find_map(|words| lower.rfind(words))?;
    Some(evidence[at..].trim_end_matches('.'))
}

/// `card` with a row for each of `parts` that has none in its Steps table. A table that isn't in
/// Desk's own form is left as it is: the parts are in the card's text all the same.
fn with_rows(card: &str, parts: &[Part]) -> String {
    let end = line_end(card);
    let lines: Vec<&str> = card.lines().collect();
    let titled = |l: &&str| l.trim().eq_ignore_ascii_case("## steps");
    if !lines.iter().any(titled) {
        let close = lines.iter().skip(1).position(|l| l.trim_end() == "---");
        let Some(body) = close.filter(|_| !parts.is_empty()).map(|n| n + 2) else {
            return card.into();
        };
        let rows: String = parts.iter().map(row).collect();
        let table = format!("\n\n## Steps\n\n{HEADER}{rows}").replace('\n', end);
        let (head, rest) = (lines[..body].join(end), lines[body..].join(end));
        return format!("{head}{table}{rest}{end}");
    }
    let Some(table) = table(&lines) else {
        return card.into();
    };
    let to = table.end;
    let known: HashSet<&str> = lines[table]
        .iter()
        .filter_map(|l| l.split('|').nth(1).map(str::trim))
        .collect();
    let new = parts.iter().filter(|p| !known.contains(p.row.as_str()));
    let new: Vec<String> = new.map(|p| row(p).trim_end().to_string()).collect();
    let mut all: Vec<&str> = lines[..to].to_vec();
    all.extend(new.iter().map(String::as_str));
    all.extend(&lines[to..]);
    all.join(end) + end
}

/// `words` as a name of whole words. None when no word is in ASCII.
fn name(words: &str) -> Option<String> {
    let plain = words.to_lowercase().replace(['\'', '’'], "");
    let mut name = String::new();
    let ascii = |w: &&str| !w.is_empty() && w.is_ascii();
    for word in plain.split(|c: char| !c.is_alphanumeric()).filter(ascii) {
        let gap = if name.is_empty() { "" } else { "-" };
        if name.len() + gap.len() + word.len() > NAME_CHARS {
            break;
        }
        name = format!("{name}{gap}{word}");
    }
    (!name.is_empty()).then_some(name)
}

fn is_row(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    id.len() <= NAME_CHARS && id.split('-').all(|w| !w.is_empty() && w.bytes().all(plain))
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn quoted(text: &str) -> String {
    format!("'{}'", flat(text).replace('\'', "''"))
}

/// A time as Desk writes one, to the second.
fn stamp(ms: u64) -> String {
    format_iso8601_utc(ms - ms % 1000).replace(".000Z", "Z")
}

/// Writes `after` whole or not at all, unless the file no longer says `before`, or its card has gone.
/// Only one of its `own` gets its folder made.
fn write(file: &Path, before: &str, after: &str, own: bool) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", file.display());
    if own {
        std::fs::create_dir_all(file.parent().unwrap_or(file)).map_err(failed)?;
    }
    let part = file.with_extension("md.ouro-tmp");
    std::fs::write(&part, after).map_err(failed)?;
    // Looked at last, so as little as possible can change in between.
    let now = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        now => now.map_err(failed),
    };
    let gone = !own && !file.with_file_name("task.md").exists();
    let written = match now {
        Ok(now) if now == before && !gone => std::fs::rename(&part, file).map_err(failed),
        Ok(_) => Err(format!("{} changed meanwhile", file.display())),
        Err(why) => Err(why),
    };
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// What `git` says to `args`, or what went wrong and in which step.
fn git(desk: &Path, args: &[&str], paths: Option<&str>, limit: Duration) -> Result<String, String> {
    run_git(git_in(desk), args, paths, limit)
}

fn run_git(
    mut c: Command,
    args: &[&str],
    paths: Option<&str>,
    limit: Duration,
) -> Result<String, String> {
    c.arg("--literal-pathspecs");
    c.args(["-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false"]);
    c.args(args).env("LC_ALL", "C");
    let said = run_until(c, paths, limit, &AtomicBool::new(false));
    let step = args.chunks(2).find(|pair| pair[0] != "-c");
    let step = step.map_or("", |pair| pair[0]);
    said.map_err(|why| format!("git {step}: {}", why.trim_start_matches("git: ")))
}

pub(super) fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// The files at `paths` on `desk` that Git would commit something of, by their paths there. None
/// when it isn't in Git. Paths stay relative: through a symlinked desk, Git takes a whole one for a
/// file outside the repository.
fn changes(
    desk: &Path,
    paths: &[String],
    limit: Duration,
) -> Result<Option<HashSet<String>>, String> {
    // 100: the old-asks import 2027-01-01; derived, so many paths fit on a command line on Windows
    // (32,767 characters), and looking at the whole desk instead is only slower
    const MOST_PATHS: usize = 100;
    let at = ["rev-parse", "--is-inside-work-tree", "--show-prefix"];
    let said = match git(desk, &at, None, limit) {
        Ok(said) => said,
        Err(why) if why.contains("not a git repository") => return Ok(None),
        Err(why) => return Err(why),
    };
    let mut lines = said.lines();
    if lines.next() != Some("true") {
        return Ok(None);
    }
    let prefix = lines.next().unwrap_or_default();
    let mut list = vec!["status", "--porcelain", "-z", "-uall", "--no-renames", "--"];
    if (1..=MOST_PATHS).contains(&paths.len()) {
        list.extend(paths.iter().map(String::as_str));
    } else {
        list.push(".");
    }
    let said = git(desk, &list, None, limit)?;
    let paths = said
        .split('\0')
        .filter_map(|l| l.get(3..)?.strip_prefix(prefix));
    Ok(Some(paths.map(String::from).collect()))
}

/// Whether a file still says what was written there, and is gone from where it was moved from.
fn as_written((desk, path, was, from): &Item) -> bool {
    let gone = from.as_ref().is_none_or(|from| !desk.join(from).exists());
    gone && std::fs::read(desk.join(path)).is_ok_and(|text| hash(&text) == *was)
}

/// Commits those of `files` that are as they were written, and nothing else that is staged or
/// changed there. The agent is at work by now, so what it changes or commits during these steps stays.
fn commit(desk: &Path, files: &[&Item], agent: &str, limit: Duration) -> Result<(), String> {
    let git = |args: &[&str], paths: Option<&str>| git(desk, args, paths, limit);
    let Some(changes) = changes(desk, &[], limit)? else {
        return Ok(());
    };
    // Where each file was moved from, if Git has to be told that it is gone.
    let from = |file: &Item| {
        let from = file.3.as_deref().map(slashed);
        from.filter(|from| changes.contains(from))
    };
    let changed = |file: &&&Item| changes.contains(&slashed(&file.1)) || from(file).is_some();
    let files = files.iter().filter(changed).copied();
    let files: Vec<&Item> = files.filter(|file| as_written(file)).collect();
    if files.is_empty() {
        return Ok(());
    }
    let said = git(&["rev-parse", "--absolute-git-dir", "--show-prefix"], None)?;
    let mut lines = said.lines();
    let repo = Path::new(lines.next().unwrap_or_default());
    let prefix = lines.next().unwrap_or_default();
    for merging in ["MERGE_HEAD", "CHERRY_PICK_HEAD"] {
        if repo.join(merging).exists() {
            return Err(format!(
                "git: {merging} is there, so that is to be finished first"
            ));
        }
    }
    // A rebase has none checked out, and giving it up would take the cards away with the commit.
    git(&["symbolic-ref", "HEAD"], None)?;
    // Before anything is staged, since without one there is no commit.
    let taken = || git(&["rev-parse", "--revs-only", "HEAD"], None);
    let email = address(|args| git(args, None), agent, taken)?.email;
    let paths = |files: &[&Item]| {
        let paths: Vec<String> = files.iter().map(|file| slashed(&file.1)).collect();
        paths.join("\0")
    };
    // They go in on stdin, since hundreds don't fit on a command line on Windows.
    let stdin = ["--pathspec-from-file=-", "--pathspec-file-nul"];
    // Forced, for a file Git had where it was moved from but ignores.
    git(&[&["add", "-f"], &stdin[..]].concat(), Some(&paths(&files)))?;
    // First which commit this goes on and what Git read, and then whether the files are as they were
    // written, so a change to one is seen here, or its commit is when this one is put in place.
    let head = git(&["rev-parse", "--revs-only", "HEAD"], None)?;
    let head = head.trim();
    let staged = git(&["ls-files", "-s", "-z", "--full-name"], None)?;
    let (kept, theirs): (Vec<&Item>, Vec<&Item>) = files.iter().partition(|file| as_written(file));
    if !theirs.is_empty() {
        git(
            &[&["reset", "-q"], &stdin[..]].concat(),
            Some(&paths(&theirs)),
        )?;
    }
    if kept.is_empty() {
        return Ok(());
    }
    // What Git read of each, and nothing for where it was.
    let ours: HashSet<String> = kept.iter().map(|f| slashed(&f.1)).collect();
    let staged = staged.split('\0').filter(|entry| {
        let path = entry.split_once('\t').map(|(_, path)| path);
        path.and_then(|path| path.strip_prefix(prefix))
            .is_some_and(|path| ours.contains(path))
    });
    let gone: Vec<String> = kept.iter().filter_map(|file| from(file)).collect();
    let none = "0".repeat(40.max(head.len()));
    let left = gone.iter().map(|path| format!("0 {none}\t{prefix}{path}"));
    let entries: Vec<String> = staged.map(String::from).chain(left).collect();
    // The commit is made beside the index, which can have someone's work in it.
    let failed = |e: std::io::Error| format!("an index for Git: {e}");
    let beside = tempfile::tempdir().map_err(failed)?;
    let beside_git = |args: &[&str], paths: Option<&str>| {
        let mut c = git_in(desk);
        c.env("GIT_INDEX_FILE", beside.path().join("index"));
        let whole = ["-c", "core.splitIndex=false", "-c", "index.sparse=false"];
        run_git(c, &[&whole[..], args].concat(), paths, limit)
    };
    let onto = if head.is_empty() { "--empty" } else { head };
    beside_git(&["read-tree", onto], None)?;
    let entries = entries.join("\0") + "\0";
    beside_git(&["update-index", "-z", "--index-info"], Some(&entries))?;
    let tree = beside_git(&["write-tree"], None)?;
    let name = format!("user.name={agent}");
    let email = format!("user.email={email}");
    let message = "Put earlier asks on cards";
    let mut commit = vec![
        "-c",
        &name,
        "-c",
        &email,
        "commit-tree",
        tree.trim(),
        "-m",
        message,
    ];
    if !head.is_empty() {
        commit.extend(["-p", head]);
    }
    let commit = git(&commit, None)?;
    if !gone.is_empty() {
        let args = ["update-index", "-z", "--force-remove", "--stdin"];
        git(&args, Some(&gone.join("\0")))?;
    }
    let log = format!("commit: {message}");
    // With no commit yet, the empty one says that there still is none.
    let put = ["update-ref", "-m", &log, "HEAD", commit.trim(), head];
    let put = git(&put, None).map(drop);
    if put.is_err() {
        // Left staged, they would undo what somebody else has committed of them.
        let all = [paths(&kept), gone.join("\0")].join("\0");
        let all = all.trim_end_matches('\0');
        _ = git(&[&["reset", "-q"], &stdin[..]].concat(), Some(all));
    }
    put
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const NOW: u64 = 1_798_761_600_000;

    struct Agent {
        dir: tempfile::TempDir,
        arc: ArcStore,
    }

    impl Agent {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("agent.json"), "{}").unwrap();
            let arc = ArcStore::open_bundle(dir.path()).unwrap();
            Self { dir, arc }
        }

        fn with_desk(git_desk: bool) -> Self {
            let agent = Self::new();
            std::fs::create_dir(agent.desk()).unwrap();
            if git_desk {
                agent.git(&["init", "-q"]);
                agent.put_card("trips/boat", "processing", "");
                agent.git(&["add", "."]);
                agent.git(&["commit", "-q", "-m", "start"]);
            }
            agent
        }

        fn desk(&self) -> PathBuf {
            self.dir.path().join("desk")
        }

        fn git(&self, args: &[&str]) -> String {
            let me = ["-c", "user.name=Nora", "-c", "user.email=nora@example.com"];
            git(&self.desk(), &[&me[..], args].concat(), None, START_LIMIT).unwrap()
        }

        fn put_card(&self, at: &str, status: &str, body: &str) {
            let dir = self.desk().join(at);
            std::fs::create_dir_all(&dir).unwrap();
            let card = format!("---\ntitle: Boat\nstatus: {status}\n---\n{body}");
            std::fs::write(dir.join("task.md"), card).unwrap();
        }

        fn ask(&self, id: &str, body: Value) {
            match self.arc.get_record(KIND_OBLIGATIONS, id).unwrap() {
                Some(was) => self
                    .arc
                    .cas_update(KIND_OBLIGATIONS, id, was.generation, &body),
                None => self.arc.put_record(KIND_OBLIGATIONS, id, &body),
            }
            .unwrap();
        }

        fn run(&self) -> Result<Option<usize>, String> {
            self.run_at(NOW)
        }

        /// Both halves, as a start and the first sweep after it do them.
        fn run_at(&self, now_ms: u64) -> Result<Option<usize>, String> {
            let _ = self.import(now_ms).start();
            self.import(now_ms).finish()
        }

        fn import(&self, now_ms: u64) -> Import<'_> {
            Import {
                arc: &self.arc,
                bundle: self.dir.path(),
                agent: "Pip",
                redactor: Arc::default(),
                now_ms,
                commit_limit: COMMIT_LIMIT,
            }
        }

        fn read(&self, at: &str) -> String {
            std::fs::read_to_string(self.desk().join(at)).unwrap()
        }

        /// The card that has `id`, by its path on the desk. There is never a second.
        fn card(&self, id: &str) -> (String, String) {
            let texts = card_files(&self.desk()).into_iter().map(|file| {
                let text = std::fs::read_to_string(&file).unwrap();
                let at = file.strip_prefix(self.desk()).unwrap();
                (at.to_string_lossy().replace('\\', "/"), text)
            });
            let mut found: Vec<_> = texts.filter(|(_, text)| has_id(text, id)).collect();
            assert_eq!(found.len(), 1, "{id}: {found:?}");
            found.remove(0)
        }
    }

    fn open_ask() -> Value {
        json!({
            "words": "Can you book the boat | and sort Nora's lunch?",
            "content": "Book the boat and lunch",
            "status": "asked",
            "createdAt": "2026-12-01T09:00:00.123Z",
            "steps": [
                {"step": "Book the boat", "done": "Booked | ref B2"},
                {"step": "Sort lunch"},
            ],
        })
    }

    fn finished_ask() -> Value {
        json!({
            "content": "Find a plumber",
            "status": "kept",
            "createdAt": "2026-11-01T09:00:00.000Z",
            "updatedAt": "2026-11-20T10:00:00.000Z",
            "returnedAt": 1_793_613_600_000_u64,
            "resolution": "Found one",
            "told": "msg-7",
            "steps": [{"step": "Ring two plumbers"}],
        })
    }

    #[test]
    fn each_old_ask_gets_one_card_and_a_commit_of_its_own_once() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600123-aa11bb", open_ask());
        agent.ask("1761987600000-cc22dd", finished_ask());
        std::fs::write(agent.desk().join("mine.txt"), "not committed").unwrap();
        agent.git(&["add", "mine.txt"]);

        assert_eq!(agent.run(), Ok(Some(2)));

        let (at, open) = agent.card("1764579600123-aa11bb");
        let name = at.strip_prefix("earlier-asks/can-you-book-the-boat-and-sort-noras-");
        assert!(name.is_some_and(|n| !n.contains("_archive")), "{at}");
        for part in [
            "title: 'Can you book the boat | and sort Nora''s lunch?'\nstatus: processing\n\
             created: '2026-12-01T09:00:00Z'\n",
            "| book-the-boat | — | — | delivered | Booked \\| ref B2 |\n\
             | sort-lunch | — | — | pending | — |\n",
            "> Can you book the boat | and sort Nora's lunch?\n",
            "- What I said I'd do: Book the boat and lunch\n",
        ] {
            assert!(open.contains(part), "{part}\n---\n{open}");
        }
        let (at, done) = agent.card("1761987600000-cc22dd");
        assert!(
            at.starts_with("earlier-asks/_archive/find-a-plumber-"),
            "{at}"
        );
        for part in [
            "status: done\n",
            "| ring-two-plumbers | — | — | dropped |",
            "- What came of it: Found one\n- Told them: msg-7\n",
            "- How it ended: kept, 2026-11-02T10:00:00Z\n",
        ] {
            assert!(done.contains(part), "{part}\n---\n{done}");
        }
        let committed = agent.git(&["show", "--name-only", "--format=%an", "HEAD"]);
        assert!(committed.starts_with("Pip\n"), "{committed}");
        assert_eq!(committed.matches("task.md").count(), 2, "{committed}");
        assert!(committed.contains("earlier-asks/track.md"), "{committed}");
        assert_eq!(agent.git(&["status", "--porcelain"]), "A  mine.txt\n");

        assert_eq!(agent.run(), Ok(None));
        assert_eq!(agent.git(&["status", "--porcelain"]), "A  mine.txt\n");
        assert_eq!(agent.arc.list(KIND_OBLIGATIONS).unwrap().len(), 2);
    }

    #[test]
    fn an_interrupted_try_is_finished_by_the_next() {
        let agent = Agent::with_desk(true);
        let ids = [
            "1764579600123-aa11bb",
            "1764579600456-dd",
            "1761987600000-cc22dd",
        ];
        // The first card written names the record whose card isn't.
        let mut first = open_ask();
        first["latestNote"] = "Comes after 1764579600456-dd".into();
        agent.ask(ids[0], first);
        let mut kept = open_ask();
        kept["keptBy"] = "trips/boat".into();
        kept["words"] = "Is the boat still on?".into();
        agent.ask(ids[1], kept);
        agent.ask(ids[2], finished_ask());
        // The last card can't be written, so the try ends with the others written.
        let blocked = agent.desk().join("trips/boat/task.md.ouro-tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(agent.run().is_err());
        assert_eq!(card_files(&agent.desk()).len(), 3);
        std::fs::remove_dir(&blocked).unwrap();
        // Then every card is written, and none is committed.
        let lock = agent.desk().join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        assert!(agent.run().is_err());
        std::fs::remove_file(&lock).unwrap();
        // Someone edits a card before the next try. That edit is theirs to commit.
        let boat = agent.desk().join("trips/boat/task.md");
        let edited = std::fs::read_to_string(&boat).unwrap() + "Mine.\n";
        std::fs::write(&boat, &edited).unwrap();

        // It says how many there were in all, whichever try took them.
        assert_eq!(agent.run(), Ok(Some(3)));
        let cards = card_files(&agent.desk()).into_iter();
        let every: String = cards.map(|f| std::fs::read_to_string(f).unwrap()).collect();
        for id in ids {
            let own = format!("- Old record: `{id}`\n");
            assert_eq!(every.matches(&own).count(), 1, "{id}: {every}");
        }
        assert_eq!(std::fs::read_to_string(&boat).unwrap(), edited);
        assert_eq!(
            agent.git(&["status", "--porcelain"]),
            " M trips/boat/task.md\n"
        );
        assert_eq!(agent.run(), Ok(None));
    }

    #[cfg(unix)]
    #[test]
    fn a_desk_linked_into_a_bigger_repository_is_committed_there() {
        let agent = Agent::with_desk(true);
        let all = agent.dir.path().join("all");
        std::fs::rename(agent.desk(), &all).unwrap();
        std::fs::create_dir(all.join("pip")).unwrap();
        std::os::unix::fs::symlink(all.join("pip"), agent.desk()).unwrap();
        agent.put_card("trips/lunch", "processing", "");
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "lunch"]);
        let mut kept = open_ask();
        kept["keptBy"] = "trips/lunch".into();
        agent.ask("1764579600123-aa11bb", kept);
        agent.ask("1761987600000-cc22dd", finished_ask());
        assert_eq!(agent.run(), Ok(Some(2)));
        assert_eq!(agent.card("1764579600123-aa11bb").0, "trips/lunch/task.md");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn it_waits_for_a_desk_which_neednt_be_in_git() {
        let agent = Agent::new();
        agent.ask("1764579600123-aa11bb", open_ask());
        assert_eq!(agent.run(), Ok(None));
        assert!(!agent.desk().exists());

        std::fs::create_dir(agent.desk()).unwrap();
        assert_eq!(agent.run(), Ok(Some(1)));
        agent.card("1764579600123-aa11bb");
        assert!(!agent.desk().join(".git").exists());
        assert_eq!(agent.run(), Ok(None));
    }

    #[test]
    fn an_ask_goes_on_the_card_that_kept_it_while_that_is_there() {
        let agent = Agent::with_desk(true);
        let kept = |by: &str| {
            let mut ask = open_ask();
            ask["keptBy"] = by.into();
            ask
        };
        let table = format!("\n## Steps\n\n{HEADER}| sort-lunch | — | — | active | — |\n\nMore.\n");
        agent.put_card("trips/boat", "processing", &table);
        agent.git(&["commit", "-qam", "steps"]);
        agent.put_card("trips/changed", "processing", "");
        agent.ask("1764579600001-aa", kept("trips/boat"));
        agent.ask("1764579600002-bb", kept("trips/gone"));
        agent.ask("1764579600003-cc", kept("trips/changed"));
        assert_eq!(agent.run(), Ok(Some(3)));

        let (at, card) = agent.card("1764579600001-aa");
        assert_eq!(at, "trips/boat/task.md");
        assert!(card.starts_with("---\ntitle: Boat\nstatus: processing\n---\n"));
        let rows = "| sort-lunch | — | — | active | — |\n\
                    | book-the-boat | — | — | delivered | Booked \\| ref B2 |\n\nMore.\n";
        assert!(card.contains(rows), "{card}");
        let at = agent.card("1764579600002-bb").0;
        assert!(at.starts_with("earlier-asks/"), "{at}");
        // An uncommitted card gets the ask, and stays its author's to commit.
        assert_eq!(agent.card("1764579600003-cc").0, "trips/changed/task.md");
        assert_eq!(agent.git(&["status", "--porcelain"]), "?? trips/changed/\n");
    }

    #[test]
    fn an_ask_already_on_a_card_on_any_desk_is_left_alone() {
        let agent = Agent::with_desk(false);
        let nora = tempfile::tempdir().unwrap();
        let desks = json!({"desks": {"nora": nora.path()}}).to_string();
        std::fs::write(agent.dir.path().join("agent.json"), desks).unwrap();
        let there = nora.path().join("_archive/trips/boat");
        std::fs::create_dir_all(&there).unwrap();
        let card = "From 1764579600123-aa11bb, `boat`.\n\n> Can you book the boat,\n> and sort \
                    Nora’s lunch\n\n1. book the boat (booked: ref B2)\n2. sort\n   lunch\n";
        std::fs::write(there.join("task.md"), card).unwrap();
        agent.ask("1764579600123-aa11bb", open_ask());
        agent.ask("1764579600123-aa11", open_ask());
        agent.ask("boat", open_ask());
        agent.ask("trips", open_ask());
        agent.ask("odd", json!("not an object"));
        assert_eq!(agent.run(), Ok(Some(3)));
        assert_eq!(card_files(&agent.desk()).len(), 3);
        assert!(agent.card("odd").1.contains("> not an object\n"));
    }

    #[test]
    fn a_card_that_only_names_an_ask_gets_what_it_lacks() {
        let agent = Agent::with_desk(true);
        let ids = ["1764579600001-aa", "1764579600002-bb", "1764579600003-cc"];
        agent.put_card(
            "trips/named",
            "processing",
            &format!("\nAfter {}.\n", ids[0]),
        );
        let half = format!(
            "\n{}: can you book the boat and sort Nora's lunch? Book the boat.\nBooked, ref B2.\n",
            ids[1]
        );
        agent.put_card("trips/half", "processing", &half);
        agent.put_card("trips/over", "done", &format!("\nAfter {}.\n", ids[2]));
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "cards"]);
        for id in ids {
            agent.ask(id, open_ask());
        }
        assert_eq!(agent.run(), Ok(Some(3)));

        let read = |at: &str| std::fs::read_to_string(agent.desk().join(at)).unwrap();
        let named = read("trips/named/task.md");
        assert!(
            named.contains("> Can you book the boat | and sort"),
            "{named}"
        );
        assert!(
            named.contains("| sort-lunch | — | — | pending | — |"),
            "{named}"
        );
        let half = read("trips/half/task.md");
        assert!(
            half.contains("| sort-lunch | — | — | pending | — |"),
            "{half}"
        );
        assert!(
            !half.contains("> Can you") && !half.contains("| book-the-boat |"),
            "{half}"
        );
        // An open ask isn't left on a finished card, where nobody would see it.
        assert!(!read("trips/over/task.md").contains("Can you"));
        let own = std::fs::read_dir(agent.desk().join("earlier-asks")).unwrap();
        assert_eq!(own.count(), 2, "track.md and one card");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn a_card_has_an_ask_only_with_its_whole_words_and_what_came_of_it() {
        let agent = Agent::with_desk(true);
        let ids = [
            "1764579600001-aa",
            "1764579600002-bb",
            "1764579600003-cc",
            "1764579600004-dd",
            "1764579600005-ee",
        ];
        let says = [
            "Ship the latest list for the test. Use the latest ownership list.",
            "Can you book the boat and sort Nora's lunch? Book the boat. Sort lunch.",
            "Find a plumber: ring two plumbers.",
            "Water the ferns.",
            "Feed the cat.",
        ];
        for (n, words) in says.iter().enumerate() {
            let text = format!("\n{}: {words}\n", ids[n]);
            agent.put_card(&format!("trips/card-{n}"), "processing", &text);
        }
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "cards"]);
        let mut short = open_ask();
        short["words"] = "Ship the latest list for the test".into();
        short["steps"] = json!([{"step": "Owner"}]);
        agent.ask(ids[0], short);
        agent.ask(ids[1], open_ask());
        agent.ask(ids[2], finished_ask());
        let ended = json!({"words": "Water the ferns", "status": "kept"});
        agent.ask(ids[3], ended);
        let ended = json!({"words": "Feed the cat", "status": "kept",
            "fulfilledAt": "2025-11-30T09:00:00Z"});
        agent.ask(ids[4], ended);
        assert_eq!(agent.run(), Ok(Some(5)));
        let lacked = [
            "`owner`: Owner",
            "Booked | ref B2",
            "Found one",
            "- How it ended: kept, time not recorded",
            "- How it ended: kept, 2025-11-30T09:00:00Z",
        ];
        for (n, lacked) in lacked.iter().enumerate() {
            let file = if n < 2 { "task.md" } else { "log.md" };
            let card = agent.read(&format!("trips/card-{n}/{file}"));
            assert!(card.contains(lacked), "{card}");
        }
        // A try that never got its receipt finds them all there, however much later it is.
        keep(&agent.arc, json!({})).unwrap();
        assert_eq!(agent.run_at(NOW + 3_600_000), Ok(Some(0)));
    }

    #[test]
    fn a_desk_git_cant_read_holds_up_only_its_commit() {
        let agent = Agent::with_desk(true);
        let nora = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(nora.path().join(".git")).unwrap();
        let desks = json!({"desks": {"nora": nora.path()}}).to_string();
        std::fs::write(agent.dir.path().join("agent.json"), desks).unwrap();
        let mut kept = open_ask();
        kept["keptBy"] = "trips/boat".into();
        agent.ask("1764579600123-aa11bb", kept);
        agent.ask("1761987600000-cc22dd", finished_ask());
        let config = agent.desk().join(".git/config");
        let good = std::fs::read(&config).unwrap();
        std::fs::write(&config, "[").unwrap();
        assert!(agent.run().is_err());
        assert_eq!(agent.card("1764579600123-aa11bb").0, "trips/boat/task.md");
        let (at, _) = agent.card("1761987600000-cc22dd");
        // The cards are in use from now on, so only the commit is tried again.
        let gone = agent.desk().join(at);
        std::fs::remove_file(&gone).unwrap();
        assert!(agent.run().is_err());
        assert!(!gone.exists());

        std::fs::write(&config, good).unwrap();
        assert_eq!(agent.run(), Ok(Some(2)));
        // Nobody could tell whether that card had someone's edits in it.
        assert_eq!(
            agent.git(&["status", "--porcelain"]),
            " M trips/boat/task.md\n"
        );
    }

    #[test]
    fn a_desk_git_cant_say_an_address_for_gets_no_commit_until_it_can() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600123-aa11bb", open_ask());
        let last = ["log", "-1", "--format=%an %ae %s"];
        // None is set, and with this one, `git log` can't say which the last commit had.
        agent.git(&["config", "log.date", "unknown"]);
        let why = agent.run().unwrap_err();
        assert!(why.contains("git log: "), "{why}");
        assert_eq!(agent.git(&["diff", "--cached", "--name-only"]), "");
        agent.git(&["config", "--unset", "log.date"]);
        assert_eq!(agent.git(&last), "Nora nora@example.com start\n");

        assert_eq!(agent.run(), Ok(Some(1)));
        let commit = "Pip nora@example.com Put earlier asks on cards\n";
        assert_eq!(agent.git(&last), commit);
    }

    #[test]
    fn two_machines_with_one_desk_write_the_same_card() {
        let (one, two) = (Agent::with_desk(false), Agent::with_desk(false));
        for agent in [&one, &two] {
            agent.ask("1764579600123-aa11bb", open_ask());
            assert_eq!(agent.run(), Ok(Some(1)));
        }
        let id = "1764579600123-aa11bb";
        assert_eq!(one.card(id), two.card(id));
    }

    /// The work is finished and nobody has told them.
    fn untold_ask(steps: Value) -> Value {
        let mut ask = finished_ask();
        ask["told"] = false.into();
        ask["steps"] = steps;
        ask["origin"] = json!({"friendId": "Nora"});
        ask
    }

    fn tell_row(card: &str) {
        let rows = card
            .lines()
            .filter(|l| l.starts_with("| tell-the-person |"));
        let rows: Vec<_> = rows.collect();
        let [row] = rows[..] else {
            panic!("{rows:?}\n{card}")
        };
        assert!(row.contains("| pending | The work is done, so don't do it again"));
        let end = "Only telling is left: no worker, the chat that talks to them does it. |";
        assert!(row.ends_with(end), "{row}");
    }

    #[test]
    fn finished_work_nobody_was_told_of_is_an_open_card_that_says_to_tell_them() {
        let agent = Agent::with_desk(true);
        let (some, none) = ("1764579600001-aa", "1764579600002-bb");
        let steps = json!([
            {"step": "Ring two plumbers", "done": "Rang both | Tuesday"},
            {"step": "Ring a third"},
        ]);
        agent.ask(some, untold_ask(steps));
        agent.ask(none, untold_ask(Value::Null));
        let told = [
            ("1764579600003-cc", Value::Null),
            ("1764579600004-dd", "not needed".into()),
            ("1764579600005-ee", "msg-7".into()),
        ];
        for (id, told) in &told {
            let mut ask = finished_ask();
            ask["told"] = told.clone();
            if told.is_null() {
                ask.as_object_mut().unwrap().remove("told");
            }
            agent.ask(id, ask);
        }
        assert_eq!(agent.run(), Ok(Some(5)));

        for id in [some, none] {
            let (at, card) = agent.card(id);
            assert!(!at.contains("_archive"), "{at}");
            assert!(card.contains("status: processing\n"), "{card}");
            assert!(card.contains("  reached: processing\n"), "{card}");
            assert!(card.contains("- What came of it: Found one\n"), "{card}");
            assert!(
                card.contains("- How it ended: kept, 2026-11-02T10:00:00Z\n"),
                "{card}"
            );
            assert!(card.contains("Tell Nora what came of"), "{card}");
            tell_row(&card);
        }
        let card = agent.card(some).1;
        let finished = "| ring-two-plumbers | — | — | delivered | Rang both \\| Tuesday |";
        assert!(card.contains(finished), "{card}");
        assert!(
            card.contains("| ring-a-third | — | — | dropped |"),
            "{card}"
        );
        for (id, _) in told {
            let (at, card) = agent.card(id);
            assert!(at.contains("_archive") && !card.contains(TELL));
        }
        let receipt = agent.arc.migration_receipt(RECEIPT).unwrap().unwrap();
        assert_eq!(receipt["told_unknown"], 1);
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
        assert_eq!(agent.run(), Ok(None));
    }

    #[test]
    fn two_to_tell_on_one_card_share_the_step_even_where_it_was_done_before() {
        let agent = Agent::with_desk(false);
        let told = format!("\n## Steps\n\n{HEADER}| {TELL} | — | — | delivered | Told them |\n");
        agent.put_card("trips/boat", "done", &told);
        for (id, words) in [
            ("1764579600001-aa", "Find a plumber"),
            ("1764579600002-bb", "Fix the tap"),
        ] {
            let mut ask = untold_ask(json!([{"step": "Tell the person", "done": "Said so"}]));
            ask["content"] = words.into();
            ask["keptBy"] = "trips/boat".into();
            agent.ask(id, ask);
        }
        assert_eq!(agent.run(), Ok(Some(2)));
        let (_, card) = agent.card("1764579600002-bb");
        tell_row(&card);
        assert!(
            card.contains("| tell-the-person-2 | — | — | delivered | Said so |"),
            "{card}"
        );
        for words in ["Find a plumber", "Fix the tap"] {
            let line = format!("- `{TELL}`: Tell Nora what came of \"{words}\"");
            assert!(card.contains(&line), "{card}");
        }
        keep(&agent.arc, json!({})).unwrap();
        assert_eq!(agent.run(), Ok(Some(0)));
    }

    const DONE: &str = "---\nschema_version: 1\ntitle: Plumber\nstatus: done\nflow:\n  since: created\n  \
        rev: 2\n  reached: done\n  deliveries: 1\nevidence:\n  kind: steps\n  ref: all\nsignoff:\n  \
        state: delivered_unsigned\n  at: null\n---\n\nStatus: done\n";

    #[test]
    fn telling_them_goes_on_the_card_that_kept_it_and_brings_a_finished_one_back() {
        let agent = Agent::with_desk(true);
        let put = |at: &str, text: &str| {
            let file = agent.desk().join(at);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        put("trips/done/task.md", DONE);
        put("trips/_archive/old/task.md", DONE);
        put("trips/_archive/old/notes/list.txt", "Two plumbers");
        put("trips/_archive/taken/task.md", DONE);
        put("trips/taken/other.txt", "");
        put("_archive/home/pipes/task.md", DONE);
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "cards"]);
        put("trips/_archive/old/mine.txt", "not committed");
        let asks = [
            ("1764579600001-aa", "trips/boat"),
            ("1764579600002-bb", "trips/done"),
            ("1764579600003-cc", "trips/old"),
            ("1764579600004-dd", "trips/taken"),
            ("1764579600005-ee", "home/pipes"),
        ];
        for (id, by) in asks {
            let mut ask = untold_ask(json!([{"step": "Ring two", "done": "Rang"}]));
            ask["keptBy"] = by.into();
            agent.ask(id, ask);
        }
        // The first try can't write the card it has just brought back.
        let blocked = agent.desk().join("trips/_archive/old/task.md.ouro-tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(agent.run().is_err());
        std::fs::remove_dir(agent.desk().join("trips/old/task.md.ouro-tmp")).unwrap();
        assert!(agent.run_at(NOW + 3_600_000).is_ok());

        for (id, at) in &asks[..3] {
            let (file, card) = agent.card(id);
            assert_eq!(file, format!("{at}/task.md"));
            assert!(card.contains("\nstatus: processing\n"), "{card}");
            assert!(
                !card.contains("signoff:") && !card.contains("reached: done"),
                "{card}"
            );
            assert!(
                card.contains("| ring-two | — | — | delivered | Rang |"),
                "{card}"
            );
            tell_row(&card);
        }
        assert!(agent.card(asks[1].0).1.contains("\n---\n\n## Steps\n"));
        assert!(agent.card(asks[1].0).1.contains("\nStatus: done\n"));
        // Where one can't come back, the ask gets a card of its own.
        for (id, _) in &asks[3..] {
            assert!(agent.card(id).0.starts_with("earlier-asks/find-a-plumber"));
        }
        let old = agent.desk().join("trips/old");
        assert!(old.join("notes/list.txt").exists());
        assert!(!agent.desk().join("trips/_archive/old").exists());
        assert_eq!(
            agent.git(&["status", "--porcelain"]),
            "?? trips/old/mine.txt\n"
        );

        // Told and finished since, it isn't brought back by a try that never got its receipt.
        let (file, card) = agent.card(asks[1].0);
        put(&file, &card.replace("status: processing", "status: done"));
        keep(&agent.arc, json!({})).unwrap();
        assert_eq!(agent.run(), Ok(Some(0)));
    }

    /// A card in the archive that Git has, and an ask it kept that nobody was told about.
    fn with_an_archived_card(id: &str) -> Agent {
        let agent = Agent::with_desk(true);
        let old = agent.desk().join("trips/_archive/old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("task.md"), DONE).unwrap();
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "cards"]);
        let mut ask = untold_ask(json!([]));
        ask["keptBy"] = "trips/old".into();
        agent.ask(id, ask);
        agent
    }

    #[test]
    fn a_card_brought_back_is_committed_whole_or_left_whole() {
        let id = "1764579600001-aa";
        let agent = with_an_archived_card(id);
        let lock = agent.desk().join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        assert!(agent.run().is_err());
        std::fs::remove_file(&lock).unwrap();
        // The first try got as far as staging what it moved.
        agent.git(&["add", "-A"]);
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(agent.git(&["status", "--porcelain"]), "");

        // One that changed before its commit is left to who changed it, old place and new.
        for put_back in [false, true] {
            let agent = with_an_archived_card(id);
            let lock = agent.desk().join(".git/index.lock");
            std::fs::write(&lock, "").unwrap();
            assert!(agent.run().is_err());
            std::fs::remove_file(&lock).unwrap();
            let old = "trips/_archive/old/task.md";
            let (file, card) = agent.card(id);
            let changed = if put_back { old } else { file.as_str() };
            let changed = agent.desk().join(changed);
            std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
            std::fs::write(changed, card + "\nTold her.\n").unwrap();
            assert_eq!(agent.run(), Ok(Some(1)));
            let old = format!("{} {old}", if put_back { " M" } else { " D" });
            assert_eq!(
                agent.git(&["status", "--porcelain", "-uall"]),
                format!("{old}\n?? trips/old/task.md\n")
            );
        }
    }

    #[test]
    fn a_file_git_has_but_ignores_comes_back_with_its_card() {
        let agent = with_an_archived_card("1764579600001-aa");
        std::fs::write(agent.desk().join(".gitignore"), "*.png\n").unwrap();
        let old = agent.desk().join("trips/_archive/old");
        std::fs::write(old.join("proof.png"), [0xff, 0xd8]).unwrap();
        agent.git(&["add", "-f", ".gitignore", "trips/_archive/old/proof.png"]);
        agent.git(&["commit", "-qm", "picture"]);
        std::fs::write(old.join("mine.png"), "not in Git").unwrap();
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(
            agent.git(&["ls-tree", "-r", "--name-only", "HEAD", "trips/"]),
            "trips/boat/task.md\ntrips/old/proof.png\ntrips/old/task.md\n"
        );
    }

    #[test]
    fn a_tidied_card_keeps_its_step_to_tell_them_and_stays_finished_once_told() {
        let id = "1764579600001-aa";
        let agent = with_an_archived_card(id);
        assert_eq!(agent.run(), Ok(Some(1)));
        let (file, card) = agent.card(id);
        let lines = card.split_inclusive('\n');
        let tidied: String = lines.filter(|l| !l.contains(CAME_OF_IT)).collect();
        assert_ne!(tidied, card);
        let again = |at: &str, text: &str| {
            let to = agent.desk().join(at);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::write(to, text).unwrap();
            // Another machine has its own receipt.
            keep(&agent.arc, json!({})).unwrap();
            agent.run().unwrap();
            agent.card(id)
        };
        tell_row(&again(&file, &tidied).1);

        let told = tidied.replace("| pending |", "| delivered |");
        let told = told.replace("status: processing", "status: done");
        let stays = |(at, card): (String, String), file: &str| {
            assert_eq!(at, file);
            assert!(card.contains("\nstatus: done\n"), "{card}");
            assert!(card.contains("| tell-the-person | — | — | delivered |"));
        };
        stays(again(&file, &told), &file);
        // In the archive again, with something else in its old place.
        std::fs::write(agent.desk().join(&file), "---\ntitle: New\n---\n").unwrap();
        let archived = "trips/_archive/old/task.md";
        stays(again(archived, &told), archived);
    }

    #[test]
    fn a_start_writes_only_what_is_left_to_do_and_commits_nothing() {
        let agent = Agent::with_desk(true);
        let (open, untold, over) = ("1764579600001-aa", "1764579600002-bb", "1764579600003-cc");
        let mut first = open_ask();
        first["keptBy"] = "trips/boat".into();
        agent.ask(open, first);
        agent.ask(untold, untold_ask(json!([])));
        agent.ask(over, finished_ask());
        let head = agent.git(&["rev-parse", "HEAD"]);

        assert_eq!(agent.import(NOW).start(), Ok(2));
        agent.card(open);
        agent.card(untold);
        let cards = card_files(&agent.desk()).into_iter();
        let every: String = cards.map(|f| std::fs::read_to_string(f).unwrap()).collect();
        assert!(!every.contains(over), "{every}");
        assert_eq!(agent.git(&["rev-parse", "HEAD"]), head);
        let receipt = agent.arc.migration_receipt(RECEIPT).unwrap().unwrap();
        assert!(
            receipt["done"] == false && receipt.get("placed").is_none(),
            "{receipt}"
        );
        assert_eq!(agent.import(NOW).start(), Ok(0));

        // Stopped there, and the agent reworded, finished and refiled one before the rest went on.
        let (at, _) = agent.card(untold);
        let moved = agent.desk().join("trips/plumber");
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::write(moved.join("task.md"), "---\nstatus: done\n---\nTold her.\n").unwrap();
        std::fs::remove_dir_all(agent.desk().join(at).parent().unwrap()).unwrap();
        assert_eq!(agent.import(NOW).start(), Ok(0));
        assert_eq!(agent.import(NOW).finish(), Ok(Some(3)));
        agent.card(over);
        assert_eq!(card_files(&agent.desk()).len(), 3);
        assert_eq!(agent.git(&["status", "--porcelain"]), "?? trips/plumber/\n");
        assert_eq!(agent.import(NOW).finish(), Ok(None));
    }

    #[test]
    fn a_card_that_changes_meanwhile_costs_only_itself() {
        let agent = Agent::with_desk(true);
        let busy = "1764579600001-aa";
        let mut kept = open_ask();
        kept["keptBy"] = "trips/boat".into();
        agent.ask(busy, kept);
        agent.ask("1764579600002-bb", open_ask());
        agent.ask("1764579600003-cc", finished_ask());
        let blocked = agent.desk().join("trips/boat/task.md.ouro-tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(agent.import(NOW).start().is_err());
        assert!(agent.import(NOW).finish().is_err());
        agent.card("1764579600002-bb");
        agent.card("1764579600003-cc");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(agent.import(NOW).finish(), Ok(Some(3)));
        assert_eq!(agent.card(busy).0, "trips/boat/task.md");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");

        // What is refused is left as it is, and a card that has gone isn't half made again.
        let boat = agent.desk().join("trips/boat/task.md");
        let now = agent.read("trips/boat/task.md");
        assert!(write(&boat, "as it was read", "mine", false).is_err());
        assert_eq!(agent.read("trips/boat/task.md"), now);
        assert!(!blocked.exists());
        let gone = agent.desk().join("trips/gone/log.md");
        assert!(write(&gone, "", "mine", false).is_err());
        assert!(!gone.parent().unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_step_that_runs_out_of_time_is_named_and_the_next_try_finishes() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        let slow = agent.desk().join(".git/info/attributes");
        std::fs::create_dir_all(slow.parent().unwrap()).unwrap();
        std::fs::write(&slow, "earlier-asks/** filter=slow\n").unwrap();
        agent.git(&["config", "filter.slow.clean", "sleep 60"]);
        let mut import = agent.import(NOW);
        import.start().unwrap();
        import.commit_limit = Duration::from_secs(5);
        let why = import.finish().unwrap_err();
        assert!(why.contains("git add: no answer in 5 s"), "{why}");
        std::fs::remove_file(&slow).unwrap();
        assert_eq!(agent.import(NOW).finish(), Ok(Some(1)));
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn a_finished_ask_goes_in_the_log_beside_a_card_that_is_there() {
        let agent = Agent::with_desk(true);
        agent.put_card("trips/lunch", "processing", "\nLunch.\n");
        agent.put_card("trips/_archive/menu", "done", "");
        let older = "\n## 2026-10-01 10:00\n\nFirst.\n";
        let newer = "\n## 2026-12-01 10:00\n\n```\n## 2025-01-01 10:00\n```\n";
        let log = format!("# Log: trips/lunch\n\nAbout it.\n{older}{newer}");
        std::fs::write(agent.desk().join("trips/lunch/log.md"), &log).unwrap();
        agent.git(&["add", "."]);
        agent.git(&["commit", "-qm", "cards"]);
        let card = agent.read("trips/lunch/task.md");
        let asks = [
            ("1764579600001-aa", "trips/lunch", "Find a plumber"),
            ("1764579600002-bb", "trips/lunch", "Fix the tap"),
            ("1764579600003-cc", "trips/boat", "Paint the boat"),
            ("1764579600004-dd", "trips/menu", "Print the menu"),
        ];
        for (id, by, words) in asks {
            let mut ask = finished_ask();
            ask["keptBy"] = by.into();
            ask["content"] = words.into();
            agent.ask(id, ask);
        }
        assert_eq!(agent.run(), Ok(Some(4)));

        assert_eq!(agent.read("trips/lunch/task.md"), card);
        assert_eq!(card_files(&agent.desk()).len(), 3);
        // By date, so what was newest in the log still is.
        let after = agent.read("trips/lunch/log.md");
        let between = after.strip_prefix(&log[..log.len() - newer.len()]).unwrap();
        let between = between.strip_suffix(newer).unwrap();
        let form = regex::Regex::new(
            r"^\n## 2026-11-02 10:00\n\n<!-- desk-log-id: [0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12} -->\n\n\*\*Asked earlier: Find a plumber\*\*\n",
        );
        assert!(form.unwrap().is_match(between), "{between}");
        for part in [
            "> Find a plumber\n",
            "- What came of it: Found one\n- Told them: msg-7\n",
            "- How it ended: kept, 2026-11-02T10:00:00Z\n- Old record: `1764579600001-aa`\n",
            "- `ring-two-plumbers`: Ring two plumbers. Not finished when this was closed\n",
            "- Old record: `1764579600002-bb`\n",
        ] {
            assert!(between.contains(part), "{part}\n---\n{between}");
        }
        assert_eq!(between.matches("- Old record: ").count(), 2, "{between}");
        for (at, title) in [
            ("trips/boat", "trips/boat"),
            ("trips/_archive/menu", "trips/menu"),
        ] {
            let made = agent.read(&format!("{at}/log.md"));
            let top = format!("# Log: {title}\n\nAppend-only record for this task, ");
            assert!(made.starts_with(&top), "{made}");
            assert!(made.contains(".\n\n## 2026-11-02 10:00\n"), "{made}");
        }
        assert_eq!(agent.git(&["status", "--porcelain"]), "");

        // A try that never got its receipt finds them in the logs.
        keep(&agent.arc, json!({})).unwrap();
        assert_eq!(agent.run_at(NOW + 3_600_000), Ok(Some(0)));
        assert_eq!(agent.read("trips/lunch/log.md"), after);
    }

    #[test]
    fn a_log_has_a_finished_ask_but_never_stands_in_for_an_open_one() {
        let agent = Agent::with_desk(true);
        let (open, over) = ("1764579600001-aa", "1764579600002-bb");
        let log = format!(
            "{open}: can you book the boat and sort Nora's lunch? Book the boat (booked, ref B2). \
             Sort lunch.\n\n{over}: find a plumber. Ring two plumbers. Found one. Kept, \
             2026-11-02T10:00:00Z\n"
        );
        std::fs::write(agent.desk().join("trips/boat/log.md"), &log).unwrap();
        for (id, mut ask) in [(open, open_ask()), (over, finished_ask())] {
            ask["keptBy"] = "trips/boat".into();
            agent.ask(id, ask);
        }
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(agent.card(open).0, "trips/boat/task.md");
        assert_eq!(agent.read("trips/boat/log.md"), log);
    }

    #[test]
    fn a_log_with_someones_edits_stays_theirs_to_commit() {
        let agent = Agent::with_desk(true);
        std::fs::write(agent.desk().join("trips/boat/log.md"), "Mine").unwrap();
        let mut ask = finished_ask();
        ask["keptBy"] = "trips/boat".into();
        agent.ask("1764579600001-aa", ask);
        assert_eq!(agent.run(), Ok(Some(1)));
        assert!(
            agent
                .read("trips/boat/log.md")
                .starts_with("Mine\n\n## 2026-11-02 10:00\n")
        );
        assert_eq!(
            agent.git(&["status", "--porcelain"]),
            "?? trips/boat/log.md\n"
        );
    }

    #[test]
    fn a_closed_ask_settles_the_steps_another_copy_left_open() {
        let id = "1764579600001-aa";
        let mut closed = open_ask();
        closed["status"] = "kept".into();
        closed["told"] = "msg-9".into();
        closed["steps"][1]["done"] = "Lunch | at noon".into();
        // The copy that has it open went first, on a card that was there and on one of its own.
        for by in [Some("trips/boat"), None] {
            let agent = Agent::with_desk(true);
            let mut open = open_ask();
            if let Some(by) = by {
                open["keptBy"] = by.into();
                closed["keptBy"] = by.into();
            } else {
                closed.as_object_mut().unwrap().remove("keptBy");
                let parking = json!({"step": "Ask about parking"});
                // Its own card is only about this, so a step that was left is over with it.
                open["steps"].as_array_mut().unwrap().push(parking.clone());
                closed["steps"]
                    .as_array_mut()
                    .unwrap()
                    .push(parking.clone());
            }
            agent.ask(id, open);
            assert_eq!(agent.run(), Ok(Some(1)));
            let (at, card) = agent.card(id);
            assert!(card.contains("| sort-lunch | — | — | pending | — |\n"));
            keep(&agent.arc, json!({})).unwrap();
            agent.ask(id, closed.clone());
            assert_eq!(agent.run(), Ok(Some(1)));
            let after = agent.read(&at);
            let lunch = "| sort-lunch | — | — | delivered | Lunch \\| at noon |\n";
            let mut wanted = card.replace("| sort-lunch | — | — | pending | — |\n", lunch);
            if by.is_none() {
                wanted = wanted.replace(
                    "| ask-about-parking | — | — | pending | — |",
                    "| ask-about-parking | — | — | dropped | Not finished when this was closed |",
                );
            }
            assert_eq!(after, wanted);
            let log = agent.read(&at.replace("task.md", "log.md"));
            assert!(log.contains("- Told them: msg-9\n"), "{log}");
            assert_eq!(agent.git(&["status", "--porcelain"]), "");
            // The copy that still has it open comes again, and finds that it is over.
            keep(&agent.arc, json!({})).unwrap();
            agent.ask(id, open_ask());
            assert_eq!(agent.run(), Ok(Some(0)));
            assert_eq!(agent.read(&at), after);
        }
    }

    #[test]
    fn a_step_someone_is_on_or_that_was_never_finished_isnt_settled() {
        let agent = Agent::with_desk(true);
        let id = "1764579600001-aa";
        let text = format!(
            "\n## Steps\n\n{HEADER}| book-the-boat | — | — | in progress | — |\n\
             | sort-lunch | — | — | pending | — |\n\n{id}\n"
        );
        agent.put_card("trips/boat", "processing", &text);
        let card = agent.read("trips/boat/task.md");
        let mut closed = open_ask();
        closed["status"] = "kept".into();
        closed["keptBy"] = "trips/boat".into();
        agent.ask(id, closed);
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(agent.read("trips/boat/task.md"), card);
    }

    #[test]
    fn an_open_ask_that_is_only_on_a_finished_card_is_still_to_tell() {
        let id = "1764579600001-aa";
        let said = format!(
            "\n{id}: can you book the boat and sort Nora's lunch? Book the boat. Booked, ref B2. \
             Sort lunch.\n"
        );
        for (at, live) in [
            ("trips/old", "trips/old"),
            ("trips/_archive/old", "trips/old"),
            ("_archive/trips/old", "earlier-asks/"),
        ] {
            let agent = Agent::with_desk(true);
            agent.put_card(at, "done", &said);
            agent.git(&["add", "."]);
            agent.git(&["commit", "-qm", "old"]);
            agent.ask(id, open_ask());
            assert_eq!(agent.import(NOW).start(), Ok(1));
            let cards = card_files(&agent.desk()).into_iter();
            let cards: Vec<String> = cards
                .filter(|file| !file.to_string_lossy().contains("_archive"))
                .map(|file| std::fs::read_to_string(file).unwrap())
                .filter(|text| text.contains(TELL))
                .collect();
            let [card] = &cards[..] else {
                panic!("{at}: {cards:?}");
            };
            assert_eq!(card_field(card, "status"), "processing", "{card}");
            assert!(card.contains("| tell-the-person | — | — | pending | The work is done, so"));
            assert!(!card.contains("| sort-lunch |"), "{card}");
            assert!(!card.contains("How it ended"), "{card}");
            let files = card_files(&agent.desk());
            assert!(
                files
                    .iter()
                    .any(|file| file.to_string_lossy().replace('\\', "/").contains(live))
            );
            assert_eq!(agent.run(), Ok(Some(1)));
            assert_eq!(agent.git(&["status", "--porcelain"]), "");
            keep(&agent.arc, json!({})).unwrap();
            assert_eq!(agent.run(), Ok(Some(0)));
        }

        // One that is on an open card too, or whose card was cancelled, is as it should be.
        for status in ["processing", "cancelled"] {
            let agent = Agent::with_desk(true);
            agent.put_card("trips/a", "done", &said);
            agent.put_card("trips/b", status, &said);
            agent.ask(id, open_ask());
            assert_eq!(agent.run(), Ok(Some(0)));
        }
    }

    #[test]
    fn two_copies_that_share_a_desk_can_both_go_first() {
        let first = Agent::with_desk(true);
        std::fs::write(
            first.desk().join(".gitattributes"),
            "**/log.md merge=union\n",
        )
        .unwrap();
        first.git(&["add", "."]);
        first.git(&["commit", "-qm", "logs keep both sides"]);
        let second = Agent::new();
        let (from, to) = (first.desk(), second.desk());
        let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
        first.git(&["clone", "-q", &from, &to]);
        let ask = |agent: &Agent, n: usize, by: Option<&str>| {
            let mut ask = finished_ask();
            ask["keptBy"] = by.into();
            ask["content"] = format!("Find plumber number {n}").into();
            agent.ask(&format!("176457960000{n}-aa"), ask);
        };
        // Some are in both stores, and each has some of its own.
        for (agent, own) in [(&first, [2, 3]), (&second, [4, 5])] {
            for n in [1, 6].into_iter().chain(own) {
                ask(agent, n, (n != 6).then_some("trips/boat"));
            }
            agent.ask("1764579600009-aa", open_ask());
            assert_eq!(agent.run(), Ok(Some(5)));
        }
        second.git(&["pull", "-q", "--rebase"]);
        // Git on Windows checks it out with the line ends of Windows.
        let log = second.read("trips/boat/log.md").replace("\r\n", "\n");
        for n in 1..6 {
            let own = format!("- Old record: `176457960000{n}-aa`\n");
            assert_eq!(log.matches(&own).count(), 1, "{log}");
            let words = format!("> Find plumber number {n}\n");
            assert_eq!(log.matches(&words).count(), 1, "{log}");
        }
        second.card("1764579600006-aa");
        second.card("1764579600009-aa");
        assert_eq!(second.git(&["status", "--porcelain"]), "");
    }

    /// The state and evidence of the row `id` on `card`.
    fn cells(card: &str, id: &str) -> (String, String) {
        let lines: Vec<&str> = card.lines().collect();
        there(&lines, id).unwrap()
    }

    #[test]
    fn a_part_that_another_card_has_is_not_new_work() {
        let agent = Agent::with_desk(true);
        let rows = [
            "| hall | — | — | delivered | Booked, ref H1 |",
            "| band | — | — | dropped | They want no band |",
            "| cake | — | — | pending | — |",
            "| tent | — | — | pending | Ordered \\| red. Waits for 2027-02-01. |",
            "| flyer | — | — | merged | Printed |",
        ];
        let party = format!("\n## Steps\n\n{HEADER}{}\n", rows.join("\n"));
        agent.put_card("trips/party", "processing", &party);
        let party = agent.read("trips/party/task.md");
        let mut ask = open_ask();
        ask["keptBy"] = "trips/boat".into();
        let parts = ["hall", "band", "cake", "tent", "flyer", "gone"];
        let steps = parts.map(
            |row| json!({"step": format!("See to the {row}"), "keptBy": format!("trips/party#{row}")}),
        );
        ask["steps"] = steps.to_vec().into();
        agent.ask("1764579600001-aa", ask);
        agent.run().unwrap();

        let (at, card) = agent.card("1764579600001-aa");
        assert_eq!(at, "trips/boat/task.md");
        let on = |row: &str| format!("Step `{row}` on `trips/party`");
        assert_eq!(cells(&card, "hall"), ("delivered".into(), on("hall")));
        assert_eq!(cells(&card, "band"), ("dropped".into(), on("band")));
        for row in ["cake", "flyer"] {
            let (state, why) = cells(&card, row);
            assert_eq!(state, "blocked");
            assert_eq!(why, format!("{}: {NOT_HERE}", on(row)));
        }
        let (state, why) = cells(&card, "tent");
        assert_eq!(state, "blocked");
        let waits = "Waits for 2027-02-01";
        assert_eq!(why, format!("{waits}. {}: {NOT_HERE}", on("tent")));
        let (state, why) = cells(&card, "gone");
        assert_eq!(state, "pending");
        assert_eq!(
            why,
            "It was to be step `gone` on `trips/party`, so look there first"
        );
        assert_eq!(agent.read("trips/party/task.md"), party);
    }

    /// The card it was kept on is over, so the ask gets one of its own.
    #[test]
    fn a_part_that_a_finished_card_did_is_not_to_do_again() {
        for status in ["done", "cancelled"] {
            let agent = Agent::with_desk(true);
            let rows = "| hall | — | — | delivered | H1 |\n| cake | — | — | pending | — |";
            let party = format!("\n## Steps\n\n{HEADER}{rows}\n");
            agent.put_card("trips/party", status, &party);
            let mut ask = open_ask();
            ask["keptBy"] = "trips/party".into();
            ask["steps"] = json!([
                {"step": "See to the hall", "keptBy": "trips/party#hall"},
                {"step": "See to the cake", "keptBy": "trips/party#cake"},
            ]);
            agent.ask("1764579600001-aa", ask);
            agent.run().unwrap();
            let (at, card) = agent.card("1764579600001-aa");
            assert!(at.starts_with(TRACK), "{at}");
            assert_eq!(cells(&card, "hall").0, "delivered");
            assert_eq!(cells(&card, "cake").0, "pending");
        }
    }

    /// The other copy finished the part after this one wrote that it is somebody else's.
    #[test]
    fn a_part_that_waited_on_another_card_ends_with_the_record() {
        let agent = Agent::with_desk(true);
        let party = format!("\n## Steps\n\n{HEADER}| cake | — | — | pending | — |\n");
        agent.put_card("trips/party", "processing", &party);
        let mut ask = open_ask();
        ask["keptBy"] = "trips/boat".into();
        ask["steps"] = json!([{"step": "See to the cake", "keptBy": "trips/party#cake"}]);
        agent.ask("1764579600001-aa", ask.clone());
        agent.import(NOW).start().unwrap();
        assert_eq!(
            cells(&agent.read("trips/boat/task.md"), "cake").0,
            "blocked"
        );

        let other = Agent::new();
        std::fs::rename(agent.desk(), other.desk()).unwrap();
        ask["status"] = "kept".into();
        ask["updatedAt"] = "2026-12-02T09:00:00.000Z".into();
        ask["steps"][0]["done"] = "Ordered from Ana".into();
        other.ask("1764579600001-aa", ask);
        other.run().unwrap();
        let card = other.read("trips/boat/task.md");
        assert_eq!(
            cells(&card, "cake"),
            ("delivered".into(), "Ordered from Ana".into())
        );
    }

    /// An agent that went back to an older version keeps new asks in the old list again.
    #[test]
    fn what_an_older_version_wrote_since_goes_on_cards_at_the_next_start() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        agent.ask("1764579600002-bb", finished_ask());
        agent.run().unwrap();
        let (at, _) = agent.card("1764579600001-aa");
        // A card in use is its owner's, whatever became of what was put on it.
        std::fs::remove_dir_all(agent.desk().join(at).parent().unwrap()).unwrap();
        agent.git(&["add", "-A"]);
        agent.git(&["commit", "-q", "-m", "Not needed"]);
        assert_eq!(agent.run().unwrap(), None);

        let mut new = open_ask();
        new["words"] = "Can you find the tent?".into();
        agent.ask("1767225600003-cc", new.clone());
        assert_eq!(agent.import(NOW).start(), Ok(1));
        assert_eq!(agent.run().unwrap(), Some(3));
        let (_, card) = agent.card("1767225600003-cc");
        assert!(card.contains("> Can you find the tent?"), "{card}");
        let cards = card_files(&agent.desk()).len();
        assert_eq!(cards, 3, "the boat's, the plumber's and the tent's");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
        assert_eq!(agent.run().unwrap(), None);

        // The older version finished it.
        new["status"] = "kept".into();
        new["told"] = "3EB0".into();
        new["updatedAt"] = "2027-01-02T09:00:00.000Z".into();
        new["steps"][1]["done"] = "Lunch is at one".into();
        let mut put_right = new.clone();
        put_right["updatedAt"] = "2027-01-03T09:00:00.000Z".into();
        agent.ask("1767225600003-cc", new);
        agent.run().unwrap();
        let (at, card) = agent.card("1767225600003-cc");
        assert_eq!(cells(&card, "sort-lunch").1, "Lunch is at one");
        let log = at.replace("task.md", LOG);
        assert!(agent.read(&log).contains("How it ended: kept"));
        assert_eq!(agent.run().unwrap(), None);

        // And then put right what came of it.
        put_right["resolution"] = "It was in the loft".into();
        agent.ask("1767225600003-cc", put_right);
        agent.run().unwrap();
        let log = agent.read(&log);
        let ids = log.lines().filter(|l| l.contains("desk-log-id"));
        assert_eq!(ids.collect::<BTreeSet<_>>().len(), 2, "{log}");
    }

    /// 2.0.775 kept no list of what it had put on cards, only when it was done.
    #[test]
    fn a_receipt_with_no_list_goes_by_its_date() {
        let agent = Agent::with_desk(true);
        let mut new = open_ask();
        agent.ask("1764579600001-aa", open_ask());
        new["createdAt"] = "2027-01-03T09:00:00.000Z".into();
        new["words"] = "Can you find the tent?".into();
        agent.ask("1767225600003-cc", new);
        let done = json!({"done": true, "at": "2027-01-02T09:00:00.000Z", "asks": 1});
        keep(&agent.arc, done).unwrap();
        agent.run().unwrap();
        agent.card("1767225600003-cc");
        assert_eq!(card_files(&agent.desk()).len(), 2);

        // One that had only the commit left kept no date either.
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        agent.import(NOW).start().unwrap();
        let placed = json!({"done": false, "files": [], "placed": 1});
        keep(&agent.arc, placed).unwrap();
        agent.ask("1767225600003-cc", finished_ask());
        assert_eq!(agent.run().unwrap(), Some(2));
        agent.card("1764579600001-aa");
        agent.card("1767225600003-cc");
        assert_eq!(agent.run().unwrap(), None);
    }

    #[test]
    fn a_new_ask_doesnt_wait_for_a_commit_that_is_stuck() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        let lock = agent.desk().join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        assert!(agent.run().is_err());
        agent.ask("1767225600003-cc", open_ask());
        assert_eq!(agent.import(NOW).start(), Ok(1));
        agent.card("1767225600003-cc");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(agent.run(), Ok(Some(2)));
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn someone_told_since_is_not_told_again() {
        let told = |mut ask: Value| {
            ask["told"] = "msg-9".into();
            ask["updatedAt"] = "2026-12-05T10:00:00.000Z".into();
            ask
        };
        let (one, two) = ("1764579600001-aa", "1764579600002-bb");
        for by in [Some("trips/boat"), None] {
            let agent = Agent::with_desk(true);
            let mut ask = untold_ask(json!([{"step": "Ring two", "done": "Rang"}]));
            ask["keptBy"] = by.into();
            agent.ask(one, ask.clone());
            if by.is_some() {
                let mut other = untold_ask(json!([]));
                other["keptBy"] = by.into();
                other["content"] = "Find a tent".into();
                agent.ask(two, other.clone());
                agent.run().unwrap();
                // They share the step, and one of them is still to tell.
                agent.ask(two, told(other));
                agent.run().unwrap();
                tell_row(&agent.read("trips/boat/task.md"));
            } else {
                agent.run().unwrap();
            }
            let (at, _) = agent.card(one);
            agent.ask(one, told(ask.clone()));
            agent.run().unwrap();
            let card = agent.read(&at);
            let row = cells(&card, TELL);
            assert_eq!(row, ("delivered".into(), "Told them: msg-9".into()));

            // The copy that hasn't heard of it comes later.
            keep(&agent.arc, json!({})).unwrap();
            agent.ask(one, ask);
            assert_eq!(agent.run(), Ok(Some(0)));
            assert_eq!(agent.read(&at), card);
            assert_eq!(agent.git(&["status", "--porcelain"]), "");
        }

        // Nor is its card brought back where the copy that told them went first.
        let agent = Agent::with_desk(true);
        let ask = untold_ask(json!([{"step": "Ring two", "done": "Rang"}]));
        agent.ask(one, told(ask.clone()));
        agent.run().unwrap();
        let (at, _) = agent.card(one);
        keep(&agent.arc, json!({})).unwrap();
        agent.ask(one, ask);
        assert_eq!(agent.run(), Ok(Some(0)));
        assert_eq!(agent.card(one).0, at);
    }

    #[test]
    fn copies_with_other_asks_write_the_same_track() {
        let tracks = ["2026-10-01T09:00:00.000Z", "2026-12-01T09:00:00.000Z"].map(|at| {
            let agent = Agent::with_desk(true);
            let mut ask = open_ask();
            ask["createdAt"] = at.into();
            agent.ask("1764579600001-aa", ask);
            agent.run().unwrap();
            agent.read("earlier-asks/track.md")
        });
        assert_eq!(tracks[0], tracks[1]);
    }

    #[test]
    fn an_edit_made_while_git_reads_the_cards_is_left_to_its_author() {
        for committed in [false, true] {
            let agent = Agent::with_desk(true);
            agent.ask("1764579600001-aa", open_ask());
            agent.import(NOW).start().unwrap();
            let (at, _) = agent.card("1764579600001-aa");
            let attributes = agent.desk().join(".git/info/attributes");
            std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
            std::fs::write(&attributes, "earlier-asks/** filter=busy\n").unwrap();
            // Someone edits the card, and may commit it, after Git has read it.
            let commit = format!(
                "export GIT_INDEX_FILE=.git/theirs\ngit read-tree HEAD\ngit add '{at}'\n\
                 git -c user.name=Nora -c user.email=nora@example.com commit -qm Mine\n"
            );
            let edit = format!(
                "cat\necho >> .git/reads\ntest $(wc -l < .git/reads) -eq 2 || exit 0\n\
                 exec > /dev/null\necho Mine >> '{at}'\n{}",
                if committed { &commit } else { "" }
            );
            std::fs::write(agent.desk().join(".git/busy.sh"), edit).unwrap();
            // By a path from the top, as a repository that carries its own filter names it.
            agent.git(&["config", "filter.busy.clean", "sh .git/busy.sh"]);
            agent.git(&["config", "filter.busy.required", "true"]);
            agent.import(NOW).finish().unwrap();
            let ours = agent.git(&["log", "-1", "--format=%an", "--", "earlier-asks/track.md"]);
            assert_eq!(ours, "Pip\n");
            assert!(agent.read(&at).ends_with("Mine\n"));
            let theirs = agent.git(&["log", "--format=%an", "--", &at]);
            let status = agent.git(&["status", "--porcelain", "-uall"]);
            if committed {
                assert_eq!((&*theirs, &*status), ("Nora\n", ""));
            } else {
                assert_eq!((&*theirs, status), ("", format!("?? {at}\n")));
            }
        }
    }

    #[test]
    fn a_merge_in_progress_is_left_alone() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        let head = agent.git(&["rev-parse", "HEAD"]);
        let merge = agent.desk().join(".git/MERGE_HEAD");
        std::fs::write(&merge, head).unwrap();
        assert!(agent.run().is_err());
        assert_eq!(agent.git(&["diff", "--cached", "--name-only"]), "");
        std::fs::remove_file(&merge).unwrap();
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    /// What is committed in a rebase goes when the rebase is given up, and the cards with it.
    #[test]
    fn nothing_is_committed_while_no_branch_is_checked_out() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        agent.git(&["checkout", "-q", "--detach"]);
        assert!(agent.run().is_err());
        assert_eq!(agent.git(&["diff", "--cached", "--name-only"]), "");
        agent.git(&["checkout", "-q", "-"]);
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(
            agent
                .card("1764579600001-aa")
                .1
                .matches("Old record")
                .count(),
            1
        );
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn a_desk_with_no_commit_yet_gets_its_first() {
        for format in ["sha1", "sha256"] {
            let agent = Agent::with_desk(false);
            agent.git(&["init", "-q", "--object-format", format]);
            agent.ask("1764579600001-aa", open_ask());
            assert_eq!(agent.run(), Ok(Some(1)), "{format}");
            assert_eq!(agent.git(&["status", "--porcelain"]), "");
        }
    }

    /// Left staged, they would undo what someone else commits of them in the meantime.
    #[test]
    fn a_commit_that_cant_be_put_in_place_leaves_nothing_staged() {
        let agent = Agent::with_desk(true);
        agent.ask("1764579600001-aa", open_ask());
        let lock = agent.desk().join(".git/HEAD.lock");
        std::fs::write(&lock, "").unwrap();
        let why = agent.run().unwrap_err();
        assert!(why.starts_with("git update-ref: "), "{why}");
        assert_eq!(agent.git(&["diff", "--cached", "--name-only"]), "");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(agent.run(), Ok(Some(1)));
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }

    /// 2.0.775 says which cards it will write before it writes them.
    #[test]
    fn a_card_an_older_version_was_stopped_before_writing_is_written() {
        let agent = Agent::with_desk(true);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        agent.import(NOW).start().unwrap();
        let receipt = agent.arc.migration_receipt(RECEIPT).unwrap().unwrap();
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let (portable, _) = agent.import(NOW).placement(&record, &key).unwrap();
        std::fs::remove_file(portable).unwrap();
        let (at, _) = agent.card(id);
        std::fs::remove_dir_all(agent.desk().join(at).parent().unwrap()).unwrap();
        keep(
            &agent.arc,
            json!({"done": false, "files": receipt["files"]}),
        )
        .unwrap();
        agent.run().unwrap();
        assert!(agent.card(id).1.contains("Old record"));
    }

    #[test]
    fn a_finished_card_removed_since_an_older_version_wrote_it_stays_removed() {
        let agent = Agent::with_desk(true);
        let id = "1764579600001-aa";
        let mut ask = open_ask();
        ask["status"] = "kept".into();
        ask["told"] = false.into();
        agent.ask(id, ask);
        agent.import(NOW).start().unwrap();
        let receipt = agent.arc.migration_receipt(RECEIPT).unwrap().unwrap();
        let (at, _) = agent.card(id);
        std::fs::remove_dir_all(agent.desk().join(at).parent().unwrap()).unwrap();
        let before = card_files(&agent.desk()).len();
        let placed = json!({"done": false, "files": receipt["files"], "placed": 1});
        keep(&agent.arc, placed).unwrap();
        agent.run().unwrap();
        assert_eq!(card_files(&agent.desk()).len(), before);
    }

    #[test]
    fn a_deleted_card_stays_deleted_after_rebuilding_from_shared_files() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        ouro_arc::export_snapshots(&agent.arc, agent.dir.path()).unwrap();
        agent.run().unwrap();
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let (portable, _) = agent.import(NOW).placement(&record, &key).unwrap();
        std::fs::remove_file(&portable).unwrap();
        let (at, card) = agent.card(id);
        std::fs::write(
            agent.desk().join(&at),
            card.replace("status: processing", "status: done"),
        )
        .unwrap();
        std::fs::remove_file(agent.desk().join(at)).unwrap();
        assert_eq!(agent.run(), Ok(None));
        assert!(
            portable.exists(),
            "an older local receipt must become portable"
        );

        let fresh = Agent::with_desk(false);
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &to.join(entry.file_name()));
                } else {
                    std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
                }
            }
        }
        copy(&agent.dir.path().join("arc"), &fresh.dir.path().join("arc"));
        copy(&agent.desk(), &fresh.desk());
        ouro_arc::rebuild_from_snapshots(fresh.dir.path(), &fresh.arc).unwrap();
        assert_eq!(
            fresh
                .arc
                .get_record(KIND_OBLIGATIONS, id)
                .unwrap()
                .unwrap()
                .generation,
            1
        );
        fresh.run().unwrap();
        assert!(card_files(&fresh.desk()).is_empty());
        assert_eq!(fresh.run(), Ok(None));
    }

    #[test]
    fn portable_placements_keep_old_versions_but_accept_new_asks_and_changes() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        agent.run().unwrap();
        let (at, card) = agent.card(id);
        let card = card.replace("status: processing", "status: done");
        std::fs::write(agent.desk().join(&at), &card).unwrap();
        keep(&agent.arc, json!({})).unwrap();
        agent.run().unwrap();
        assert_eq!(agent.read(&at), card);

        std::fs::write(
            agent.desk().join(&at),
            card.replace("status: done", "status: processing").replace(
                "| sort-lunch | — | — | pending | — |",
                "| sort-lunch | — | — | delivered | Lunch is at one |",
            ),
        )
        .unwrap();
        let mut newer = open_ask();
        newer["steps"].as_array_mut().unwrap().push(json!({
            "step": "Find the tent", "done": "It is in the loft"
        }));
        newer["updatedAt"] = "2027-01-03T09:00:00.000Z".into();
        agent.ask(id, newer);
        agent.run().unwrap();
        assert_eq!(cells(&agent.read(&at), "sort-lunch").1, "Lunch is at one");
        assert_eq!(
            cells(&agent.read(&at), "find-the-tent").1,
            "It is in the loft"
        );

        agent.ask(id, open_ask());
        keep(&agent.arc, json!({})).unwrap();
        agent.run().unwrap();
        assert_eq!(cells(&agent.read(&at), "sort-lunch").1, "Lunch is at one");

        agent.ask("1764579600002-bb", finished_ask());
        agent.ask("1764579600003-cc", open_ask());
        agent.run().unwrap();
        assert!(agent.card("1764579600002-bb").1.contains("status: done"));
        assert!(
            agent
                .card("1764579600003-cc")
                .1
                .contains("status: processing")
        );
        assert_eq!(agent.run(), Ok(None));
    }

    #[test]
    fn a_failed_placement_has_no_portable_receipt_and_bad_receipts_are_reported() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        let blocked = agent.desk().join(TRACK);
        std::fs::write(&blocked, "not a folder").unwrap();
        assert!(agent.run().is_err());
        let import = agent.import(NOW);
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let (receipt, _) = import.placement(&record, &key).unwrap();
        assert!(!receipt.exists());
        std::fs::remove_file(&blocked).unwrap();
        agent.run().unwrap();
        assert!(receipt.exists());
        std::fs::write(&receipt, "{broken").unwrap();
        let why = agent.run().unwrap_err();
        assert!(why.contains(&receipt.display().to_string()), "{why}");
    }

    #[test]
    fn two_copies_can_acknowledge_the_same_placement_together() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let records = vec![((key.clone(), record.generation), KIND_OBLIGATIONS, record)];
        let on = BTreeMap::from([(key, 1)]);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| agent.import(NOW).remember(&on, &records));
            let second = scope.spawn(|| agent.import(NOW).remember(&on, &records));
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
        });
        let (path, _) = agent
            .import(NOW)
            .placement(&records[0].2, &records[0].0.0)
            .unwrap();
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap();
        assert_eq!(files.count(), 1);
        assert!(
            agent
                .import(NOW)
                .placed(&records[0].2, &records[0].0.0)
                .unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn portable_placements_work_in_deep_windows_bundles() {
        let agent = Agent::new();
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let on = BTreeMap::from([(key.clone(), record.generation)]);
        let records = vec![((key, record.generation), KIND_OBLIGATIONS, record)];
        let bundle = agent.dir.path().join("a".repeat(60)).join("b".repeat(60));
        std::fs::create_dir_all(&bundle).unwrap();
        let import = Import {
            bundle: &bundle,
            ..agent.import(NOW)
        };
        import.remember(&on, &records).unwrap();
        assert!(import.placed(&records[0].2, &records[0].0.0).unwrap());
    }

    #[test]
    fn portable_receipts_cover_an_unseen_older_version_of_deleted_work() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        let older = open_ask();
        let mut newer = older.clone();
        newer["updatedAt"] = "2027-01-03T09:00:00.000Z".into();
        newer["steps"][1]["done"] = "Lunch is at one".into();
        agent.ask(id, newer);
        agent.run().unwrap();
        let (at, _) = agent.card(id);
        std::fs::remove_file(agent.desk().join(at)).unwrap();
        agent.ask(id, older);
        keep(&agent.arc, json!({})).unwrap();
        agent.run().unwrap();
        assert!(card_files(&agent.desk()).is_empty());
        let mut latest = open_ask();
        latest["updatedAt"] = "2027-01-04T09:00:00.000Z".into();
        latest["steps"][1]["done"] = "Lunch moved to two".into();
        agent.ask(id, latest);
        agent.run().unwrap();
        assert_eq!(
            cells(&agent.card(id).1, "sort-lunch").1,
            "Lunch moved to two"
        );
    }

    #[test]
    fn portable_receipts_follow_the_version_placed_during_a_concurrent_update() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        agent.ask(id, open_ask());
        let import = agent.import(NOW);
        let record = agent.arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
        let key = format!("{KIND_OBLIGATIONS}/{id}");
        let (receipt, _) = import.placement(&record, &key).unwrap();
        let mut page = Page::new(&agent.desk(), String::new());
        page.own = true;
        page.after = "successfully placed".into();
        page.asks.push((key, record.generation));
        let mut so_far = import.so_far().unwrap().unwrap();
        let records = vec![(page.asks[0].clone(), KIND_OBLIGATIONS, record)];
        let mut newer = open_ask();
        newer["updatedAt"] = "2027-01-03T09:00:00.000Z".into();
        agent.ask(id, newer);
        import
            .write_down(
                BTreeMap::from([(agent.desk().join("task.md"), page)]),
                &mut so_far,
                &records,
            )
            .unwrap();
        assert!(
            receipt.exists(),
            "the successfully written old version needs its receipt"
        );
    }

    #[test]
    fn a_stale_version_arriving_between_receipt_scan_and_placement_stays_deleted() {
        let agent = Agent::with_desk(false);
        let id = "1764579600001-aa";
        let version = |at: &str| {
            let mut body = open_ask();
            body["updatedAt"] = at.into();
            body
        };
        agent.ask(id, version("2027-01-03T09:00:00.000Z"));
        agent.run().unwrap();
        let (at, _) = agent.card(id);
        std::fs::remove_file(agent.desk().join(at)).unwrap();
        agent.ask(id, version("2027-01-04T09:00:00.000Z"));
        let import = agent.import(NOW);
        let mut so_far = import.so_far().unwrap().unwrap();
        agent.ask(id, version("2027-01-02T09:00:00.000Z"));
        import.place(true, &mut so_far).unwrap();
        assert!(card_files(&agent.desk()).is_empty());
        agent.ask(id, version("2027-01-05T09:00:00.000Z"));
        agent.run().unwrap();
        assert_eq!(card_files(&agent.desk()).len(), 1);
    }

    /// 2.0.775 wrote the cards and was stopped before it committed them.
    #[test]
    fn what_was_done_on_a_card_since_an_older_version_wrote_it_stays_done() {
        let agent = Agent::with_desk(true);
        let (done, gone) = ("1764579600001-aa", "1764579600002-bb");
        agent.ask(done, open_ask());
        let mut other = open_ask();
        other["words"] = "Can you find the tent?".into();
        agent.ask(gone, other);
        agent.import(NOW).start().unwrap();
        let receipt = agent.arc.migration_receipt(RECEIPT).unwrap().unwrap();
        let (at, card) = agent.card(done);
        let card = card.replace("status: processing", "status: done");
        std::fs::write(agent.desk().join(&at), &card).unwrap();
        let (removed, _) = agent.card(gone);
        std::fs::remove_dir_all(agent.desk().join(removed).parent().unwrap()).unwrap();
        let placed = json!({"done": false, "files": receipt["files"], "placed": 2});
        keep(&agent.arc, placed).unwrap();
        assert_eq!(agent.run(), Ok(Some(2)));
        assert_eq!(agent.read(&at), card);
        assert_eq!(card_files(&agent.desk()).len(), 2);
    }

    #[test]
    fn a_step_that_couldnt_be_settled_is_settled_by_the_next_try() {
        let agent = Agent::with_desk(true);
        let id = "1764579600001-aa";
        let mut ask = open_ask();
        ask["keptBy"] = "trips/boat".into();
        agent.ask(id, ask.clone());
        agent.run().unwrap();
        ask["status"] = "kept".into();
        ask["told"] = "msg-9".into();
        ask["steps"][1]["done"] = "Lunch is at one".into();
        agent.ask(id, ask);
        let blocked = agent.desk().join("trips/boat/task.md.ouro-tmp");
        std::fs::create_dir(&blocked).unwrap();
        // The first writes the log alone, and the second finds it there.
        assert!(agent.run().is_err());
        assert!(agent.run().is_err());
        std::fs::remove_dir(&blocked).unwrap();
        agent.run().unwrap();
        let card = agent.read("trips/boat/task.md");
        assert_eq!(cells(&card, "sort-lunch").0, "delivered");
        let log = agent.read("trips/boat/log.md");
        assert_eq!(log.matches("How it ended").count(), 1, "{log}");
        assert_eq!(agent.git(&["status", "--porcelain"]), "");
    }
}
