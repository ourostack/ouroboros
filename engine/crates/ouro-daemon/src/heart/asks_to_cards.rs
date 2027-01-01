//! Older versions kept what people asked for, and what the agent promised, as `obligations`
//! records that every turn showed. Those live on desk cards now. This puts each old one on a card,
//! once per store, before the first turn: its receipt says it is done. The records stay as they are,
//! for `look_up` and `ouro-v2 obligations`.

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
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const RECEIPT: &str = "old-asks-on-cards";
const TRACK: &str = "earlier-asks";
const CAME_OF_IT: &str = "What came of it";
/// The step that is only to tell them. Desk's starter knows it by this name and opens no worker.
const TELL: &str = "tell-the-person";
const HEADER: &str = "| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n";
/// Desk's row names go up to this.
const NAME_CHARS: usize = 40;

/// The files an unfinished try was writing: each one's desk, its path there, the text's hash and the
/// path it was moved from, if it was. One that says anything else by now is its author's to commit,
/// old place and new.
type Written = BTreeSet<(PathBuf, PathBuf, String, Option<PathBuf>)>;

/// A file to commit, by its path on its desk, and the one it was moved from.
type Move = (String, Option<String>);

impl Daemon {
    /// Moves what older versions kept as promises to where it is read now, and says how many
    /// records changed tables. The next try goes on from an error.
    pub fn put_old_asks_on_cards(&self) -> usize {
        let root = self.bundle().root();
        if !bundle_db_path(root).exists() {
            return 0;
        }
        let now_ms = self.clock().now_ms();
        let say = |name: &str, level: Level| TelemetryEvent::new("scheduler", name, level, now_ms);
        let failed = |name: &str, why: String| {
            let event = say(name, Level::Warn).attr("error", why);
            self.telemetry_sink().emit(event);
        };
        let arc = self.arc_store().map_err(|e| e.to_string());
        let folded = arc.and_then(|arc| {
            let folded = arc.fold_old_promises().map_err(|e| e.to_string())?;
            Ok((arc, folded))
        });
        let (arc, folded) = match folded {
            Ok(done) => done,
            Err(why) => {
                failed("old_promises_not_moved", why);
                return 0;
            }
        };
        if folded > 0 {
            self.mark_snapshots_dirty();
        }
        let name = &self.bundle().agent.name;
        match run(&arc, root, name, &self.redactor(), now_ms) {
            Ok(None) => {}
            Ok(Some(asks)) => {
                let event = say("old_asks_on_cards", Level::Info).attr("asks", asks as u64);
                self.telemetry_sink().emit(event);
            }
            Err(why) => failed("old_asks_not_on_cards", why),
        }
        folded
    }
}

/// Puts every old record that no card has whole on one, and says how many it put there, or `None`
/// when there was nothing to do: it was done before, or the agent has no desk yet. An error leaves
/// what is written, and the next try goes on from there.
fn run(
    arc: &ArcStore,
    bundle: &Path,
    agent: &str,
    redactor: &SecretRedactor,
    now_ms: u64,
) -> Result<Option<usize>, String> {
    let receipt = arc.migration_receipt(RECEIPT).map_err(|e| e.to_string())?;
    let receipt = receipt.unwrap_or_default();
    if receipt["done"] == true || !bundle.join("desk").is_dir() {
        return Ok(None);
    }
    let mut written: Written = serde_json::from_value(receipt["files"].clone()).unwrap_or_default();
    // Once every card is written they are in use, so a later try only commits.
    let (asks, told_unknown) = match receipt["placed"].as_u64() {
        Some(asks) => (asks as usize, receipt["told_unknown"].clone()),
        None => place(arc, bundle, redactor, now_ms, &mut written)?,
    };
    let mut by_desk: BTreeMap<&Path, Vec<Move>> = BTreeMap::new();
    for (desk, path, was, from) in &written {
        let file = desk.join(path);
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let gone = from.as_ref().is_none_or(|from| !desk.join(from).exists());
        if file.exists() && gone && hash(&text) == *was {
            let from = from.as_deref().map(slashed);
            by_desk.entry(desk).or_default().push((slashed(path), from));
        }
    }
    let commits = by_desk.into_iter();
    let commits: Vec<_> = commits
        .map(|(desk, paths)| commit(desk, &paths, agent))
        .collect();
    commits.into_iter().collect::<Result<(), _>>()?;
    let at = format_iso8601_utc(now_ms);
    let done = json!({"done": true, "at": at, "asks": asks, "told_unknown": told_unknown});
    keep(arc, done)?;
    Ok(Some(asks))
}

fn keep(arc: &ArcStore, receipt: Value) -> Result<(), String> {
    let kept = arc.put_migration_receipt(RECEIPT, &receipt);
    kept.map_err(|e| e.to_string())
}

/// Writes the cards, adds each to `written` before that, and says how many asks they took and how many
/// kept ones don't say whether anyone was told.
fn place(
    arc: &ArcStore,
    bundle: &Path,
    redactor: &SecretRedactor,
    now_ms: u64,
    written: &mut Written,
) -> Result<(usize, Value), String> {
    let own = bundle.join("desk");
    let desks = DeskRoots::read(bundle);
    if desks.partial {
        return Err("agent.json, or a desk it names, can't be read".into());
    }
    let mut records = Vec::new();
    for kind in [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER] {
        let list = arc.list(kind).map_err(|e| e.to_string())?;
        records.extend(list.into_iter().map(|record| (kind, record)));
    }
    let unknown = records
        .iter()
        .filter(|(_, record)| record.body["status"] == "kept" && record.body.get("told").is_none());
    let unknown = json!(unknown.count());
    let mut cards = Vec::new();
    for (_, desk) in &desks.roots {
        for file in card_files(desk) {
            if let Ok(text) = std::fs::read_to_string(&file) {
                let mut folders = file.strip_prefix(desk).unwrap_or(&file).iter();
                cards.push(Card {
                    archived: folders.any(|f| f == "_archive"),
                    desk: desk.clone(),
                    file,
                    text,
                });
            }
        }
    }
    cards.sort_by_key(|card| card.archived);

    let friends = FriendRoster::load(bundle);
    // Each file's text before and after.
    let mut pages: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut desk_of = BTreeMap::new();
    // Where an archived card with something left to do goes back to.
    let mut back = BTreeMap::new();
    let mut asks = 0;
    for (kind, record) in &records {
        let mut ask = Ask::read(kind, record, &friends, redactor, now_ms);
        // A card can name a record in passing, so its id alone doesn't say that its ask is there.
        let named = cards.iter().filter(|card| has_id(&card.text, &record.id));
        let named: Vec<&Card> = named.collect();
        if named.iter().any(|card| ask.is_on(&card.text)) {
            continue;
        }
        asks += 1;
        let kept = ask.kept_by.as_deref().and_then(|by| {
            let id = by.split('#').next().unwrap_or(by);
            find_card(bundle, id)
        });
        let takes = |card: &&Card| match card_field(&card.text, "status").as_str() {
            "cancelled" => false,
            "done" if ask.open => false,
            _ => !ask.to_do() || !card.archived || (ask.untold && live_file(card).is_some()),
        };
        // The one that got the step to tell them has the ask, whatever became of it since.
        let got = |card: &&&Card| ask.untold && !ask.to_tell(&card.text);
        let got = named.iter().find(got).copied();
        if let Some(card) = got.or_else(|| kept.iter().chain(named).find(takes)) {
            if has_id(&card.text, &record.id) {
                ask.leave_out_what_is_on(&card.text);
            }
            let page = pages
                .entry(card.file.clone())
                .or_insert_with(|| (card.text.clone(), card.text.clone()));
            page.1 = ask.onto(&page.1);
            if ask.to_tell(&card.text) {
                page.1 = reopened(&page.1);
                if let Some(live) = live_file(card).filter(|_| card.archived) {
                    back.insert(card.file.clone(), live);
                }
            }
            desk_of.insert(card.file.clone(), card.desk.clone());
            continue;
        }
        let track = own.join(TRACK);
        let folder = if ask.to_do() {
            track.clone()
        } else {
            track.join("_archive")
        };
        let file = folder.join(&ask.slug).join("task.md");
        if file.exists() {
            continue;
        }
        let about = track.join("track.md");
        if !about.exists() {
            let page = track_page(&ask.created);
            pages.entry(about.clone()).or_insert((String::new(), page));
            desk_of.insert(about, own.clone());
        }
        pages.insert(file.clone(), (String::new(), ask.page()));
        desk_of.insert(file, own.clone());
    }

    // What Git would commit on each desk this writes to, before it does.
    let desks: BTreeSet<PathBuf> = desk_of.values().cloned().collect();
    let edits: BTreeMap<_, _> = desks
        .into_iter()
        .map(|d| (d.clone(), changes(&d)))
        .collect();
    for (file, (before, after)) in &pages {
        if let Some(desk) = desk_of.remove(file)
            && let Ok(path) = file.strip_prefix(&desk)
            // A card with someone's edits in it, or one Git can't tell about, is theirs to commit
            // with this in it.
            && (before.is_empty()
                || match &edits[&desk] {
                    Ok(edits) => !edits.as_ref().is_some_and(|e| e.contains(&slashed(path))),
                    Err(_) => false,
                })
        {
            let Some(live) = back.get(file) else {
                written.insert((desk.clone(), path.to_path_buf(), hash(after), None));
                continue;
            };
            if let Ok(Some(edits)) = &edits[&desk] {
                written.extend(moved(&desk, path, live, after, edits)?);
            }
        }
    }
    keep(arc, json!({"done": false, "files": written}))?;
    for (file, (before, after)) in &pages {
        let live = back.get(file);
        if let Some((from, to)) = live.and_then(|live| file.parent().zip(live.parent())) {
            std::fs::rename(from, to).map_err(|e| format!("{}: {e}", from.display()))?;
        }
        write(live.unwrap_or(file), before, after)?;
    }
    let placed = json!({
        "done": false, "files": written, "placed": asks, "told_unknown": unknown,
    });
    keep(arc, placed)?;
    Ok((asks, unknown))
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
    let files = git(desk, &["ls-files", "-z", "--", &slashed(from)], None)?;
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
            true => after.to_string(),
            false => std::fs::read_to_string(desk.join(old)).unwrap_or_default(),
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

fn hash(text: &str) -> String {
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

struct Part {
    row: String,
    words: String,
    state: &'static str,
    evidence: String,
    /// The row of another card that has this part.
    elsewhere: Option<String>,
}

impl Part {
    fn is_on(&self, card: &str) -> bool {
        says(card, &self.words) && (self.state != "delivered" || says(card, &self.evidence))
    }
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
            ("Told them", "told"),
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
        let card = kept_by.as_deref().and_then(|by| by.split('#').next());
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
            let elsewhere = on.filter(|(by, _)| card != Some(by));
            parts.push(Part {
                row: fresh,
                words,
                state,
                evidence,
                elsewhere: elsewhere.map(|(by, row)| format!("{by}#{row}")),
            });
        }
        // The same record gets the same card on each of the agent's machines.
        let mut mark = hash(&format!("{kind}/{}", record.id));
        // unseen: a hash, for the card's file name
        mark.truncate(6);
        let who = body["origin"]["friendId"].as_str();
        let who = who.map(|id| friends.identity_for_turn(id).display_name().to_string());
        // Closing one as kept wrote `false` here until a message that told them was named.
        let untold = !open && body["status"] == "kept" && body["told"] == false;
        if untold {
            let who = who.as_deref().unwrap_or("them");
            parts.push(Part {
                row: TELL.into(),
                words: format!("Tell {who} what came of \"{}\"", gist(&words)),
                state: "pending",
                evidence: "The work is done, so don't do it again; if you have told them since, \
                           this is done too. Only telling is left: no worker, the chat that talks \
                           to them does it."
                    .into(),
                elsewhere: None,
            });
        }
        Self {
            id: record.id.clone(),
            slug: format!("{}-{mark}", name(&words).unwrap_or_else(|| "ask".into())),
            title: gist(&words),
            told: false,
            promised: promised.filter(|p| *p != words),
            words,
            who,
            open,
            untold,
            created: stamp(created),
            updated: stamp(updated),
            dated,
            more,
            outcome: text("status").unwrap_or_else(|| "closed".into()),
            kept_by,
            parts,
        }
    }

    /// Whether something is left to do for it.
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
            say("How it ended", &self.ending());
        }
        text.push_str(&format!("- Old record: `{}`\n", self.id));
        if !self.parts.is_empty() {
            text.push_str("\nThe parts, in the words they were written down in:\n\n");
        }
        for part in &self.parts {
            text.push_str(&format!("- `{}`: {}", part.row, flat(&part.words)));
            if let Some(at) = &part.elsewhere {
                text.push_str(&format!(" (also `{at}`)"));
            }
            if !part.evidence.is_empty() {
                text.push_str(&format!(". {}", flat(&part.evidence)));
            }
            text.push('\n');
        }
        text
    }
}

fn track_page(created: &str) -> String {
    let created = quoted(created);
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

/// `card` with a row for each of `parts` that has none in its Steps table. A table that isn't in
/// Desk's own form is left as it is: the parts are in the card's text all the same.
fn with_rows(card: &str, parts: &[Part]) -> String {
    let end = line_end(card);
    let lines: Vec<&str> = card.lines().collect();
    let titled = |l: &&str| l.trim().eq_ignore_ascii_case("## steps");
    let Some(steps) = lines.iter().position(titled) else {
        let close = lines.iter().skip(1).position(|l| l.trim_end() == "---");
        let Some(body) = close.filter(|_| !parts.is_empty()).map(|n| n + 2) else {
            return card.into();
        };
        let rows: String = parts.iter().map(row).collect();
        let table = format!("\n\n## Steps\n\n{HEADER}{rows}").replace('\n', end);
        let (head, rest) = (lines[..body].join(end), lines[body..].join(end));
        return format!("{head}{table}{rest}{end}");
    };
    let from = lines[steps + 1..].iter().position(|l| !l.trim().is_empty());
    let from = steps + 1 + from.unwrap_or(0);
    let plain = |l: &str| l.replace(' ', "").to_lowercase();
    if (lines.get(from)).is_none_or(|l| plain(l) != "|step|dependson|repo|state|evidence|") {
        return card.into();
    }
    let to = from + (lines[from..].iter().take_while(|l| l.starts_with('|'))).count();
    let known: HashSet<&str> = lines[from..to]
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

/// Writes `after` whole or not at all, unless the file no longer says `before`.
fn write(file: &Path, before: &str, after: &str) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", file.display());
    let now = std::fs::read_to_string(file).unwrap_or_default();
    if now != before {
        return Err(format!("{} changed meanwhile", file.display()));
    }
    std::fs::create_dir_all(file.parent().unwrap_or(file)).map_err(failed)?;
    let part = file.with_extension("md.ouro-tmp");
    std::fs::write(&part, after).map_err(failed)?;
    std::fs::rename(&part, file).map_err(failed)
}

fn git(desk: &Path, args: &[&str], paths: Option<&str>) -> Result<String, String> {
    // 10 s: the old-asks import (#6060) 12-31, a local step that the agent's start waits for; guess, not measured
    const STEP_LIMIT: Duration = Duration::from_secs(10);
    let mut c = git_in(desk);
    c.arg("--literal-pathspecs");
    c.args(["-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false"]);
    c.args(args).env("LC_ALL", "C");
    run_until(c, paths, STEP_LIMIT, &AtomicBool::new(false))
}

fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// The files on `desk` that Git would commit something of, by their paths there. None when it isn't
/// in Git. Paths stay relative: through a symlinked desk, Git takes a whole one for a file outside
/// the repository.
fn changes(desk: &Path) -> Result<Option<HashSet<String>>, String> {
    let at = ["rev-parse", "--is-inside-work-tree", "--show-prefix"];
    let said = match git(desk, &at, None) {
        Ok(said) => said,
        Err(why) if why.contains("not a git repository") => return Ok(None),
        Err(why) => return Err(why),
    };
    let mut lines = said.lines();
    if lines.next() != Some("true") {
        return Ok(None);
    }
    let prefix = lines.next().unwrap_or_default();
    let list = [
        "status",
        "--porcelain",
        "-z",
        "-uall",
        "--no-renames",
        "--",
        ".",
    ];
    let said = git(desk, &list, None)?;
    let paths = said
        .split('\0')
        .filter_map(|l| l.get(3..)?.strip_prefix(prefix));
    Ok(Some(paths.map(String::from).collect()))
}

/// Commits `files` and nothing else that is staged or changed there.
fn commit(desk: &Path, files: &[Move], agent: &str) -> Result<(), String> {
    let Some(changes) = changes(desk)? else {
        return Ok(());
    };
    let (mut there, mut changed) = (Vec::new(), Vec::new());
    for (path, from) in files {
        let from = from.as_deref().filter(|from| changes.contains(*from));
        if from.is_some() || changes.contains(path) {
            there.push(path.as_str());
            changed.extend(from);
        }
    }
    if there.is_empty() {
        return Ok(());
    }
    changed.extend(&there);
    // They go in on stdin, since hundreds don't fit on a command line on Windows.
    let listed = ["--pathspec-from-file=-", "--pathspec-file-nul"];
    // Forced, for a file Git had where it was moved from but ignores. Git refuses to add one that is
    // gone once it has been told so, and commits it all the same.
    let add = [&["add", "-f"], &listed[..]].concat();
    git(desk, &add, Some(&there.join("\0")))?;
    let changed = changed.join("\0");
    let name = format!("user.name={agent}");
    let email = address(|args| git(desk, args, None), agent, "HEAD");
    let email = format!("user.email={email}");
    let commit = ["-c", &name, "-c", &email, "commit", "-q", "--only"];
    let commit = [&commit[..], &["-m", "Put earlier asks on cards"], &listed].concat();
    git(desk, &commit, Some(&changed)).map(drop)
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
            git(&self.desk(), &[&me[..], args].concat(), None).unwrap()
        }

        fn put_card(&self, at: &str, status: &str, body: &str) {
            let dir = self.desk().join(at);
            std::fs::create_dir_all(&dir).unwrap();
            let card = format!("---\ntitle: Boat\nstatus: {status}\n---\n{body}");
            std::fs::write(dir.join("task.md"), card).unwrap();
        }

        fn ask(&self, id: &str, body: Value) {
            self.arc.put_record(KIND_OBLIGATIONS, id, &body).unwrap();
        }

        fn run(&self) -> Result<Option<usize>, String> {
            self.run_at(NOW)
        }

        fn run_at(&self, now_ms: u64) -> Result<Option<usize>, String> {
            let hidden = SecretRedactor::default();
            run(&self.arc, self.dir.path(), "Pip", &hidden, now_ms)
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

        // An older version on another machine can still write one. It was done once, and stays so.
        agent.ask("1764579600999-ee33ff", open_ask());
        assert_eq!(agent.run(), Ok(None));
        assert_eq!(agent.git(&["status", "--porcelain"]), "A  mine.txt\n");
        assert_eq!(agent.arc.list(KIND_OBLIGATIONS).unwrap().len(), 3);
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

        assert_eq!(agent.run(), Ok(Some(1)));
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
            let file = agent.desk().join(format!("trips/card-{n}/task.md"));
            let card = std::fs::read_to_string(file).unwrap();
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
}
