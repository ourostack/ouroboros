//! Older versions kept what people asked for, and what the agent promised, as `obligations`
//! records that every turn showed. Those live on desk cards now. This puts each old one on a card,
//! once per store: its receipt says it is done. The records stay as they are, for `recall_memory`
//! and `ouro-v2 obligations`.

use super::cards::{card_field, card_files, find_card};
use super::git::{address, git_in, run_until};
use crate::friend_context::FriendRoster;
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, Record, lifecycle_open};
use ouro_arc::{closed_ms, created_ms, format_iso8601_utc, record_time_ms};
use ouro_core::redact::SecretRedactor;
use ouro_mind::bundle::DeskRoots;
use ouro_mind::now::gist;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const RECEIPT: &str = "old-asks-on-cards";
const TRACK: &str = "earlier-asks";
const HEADER: &str = "| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n";
/// Desk's row names go up to this.
const NAME_CHARS: usize = 40;

/// What an unfinished try leaves for the next.
#[derive(Default, Serialize, Deserialize)]
struct Unfinished {
    /// The records it was putting on cards, by kind and id. Their cards can name each other, so
    /// only a card's own line about one counts for these.
    records: BTreeSet<(String, String)>,
    /// Each file it was writing: its desk, its path there and the text's hash. One that says
    /// anything else by now is its author's to commit.
    files: BTreeSet<(PathBuf, PathBuf, String)>,
}

/// Puts every old record whose id is on no card on one, and says how many it put there, or `None`
/// when there was nothing to do: it was done before, or the agent has no desk yet. An error leaves
/// what is written, and the next try goes on from there.
pub(super) fn run(
    arc: &ArcStore,
    bundle: &Path,
    agent: &str,
    redactor: &SecretRedactor,
    now_ms: u64,
) -> Result<Option<usize>, String> {
    let receipt = arc.migration_receipt(RECEIPT).map_err(|e| e.to_string())?;
    let receipt = receipt.unwrap_or_default();
    let own = bundle.join("desk");
    if receipt["done"] == true || !own.is_dir() {
        return Ok(None);
    }
    let desks = DeskRoots::read(bundle);
    if desks.partial {
        return Err("agent.json, or a desk it names, can't be read".into());
    }
    let mut records = Vec::new();
    for kind in [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER] {
        let list = arc.list(kind).map_err(|e| e.to_string())?;
        records.extend(list.into_iter().map(|record| (kind, record)));
    }
    let mut unfinished: Unfinished = serde_json::from_value(receipt).unwrap_or_default();
    for file in desks.roots.iter().flat_map(|(_, desk)| card_files(desk)) {
        if let Ok(card) = std::fs::read_to_string(file) {
            records.retain(|(kind, record)| {
                let key = (kind.to_string(), record.id.clone());
                match unfinished.records.contains(&key) {
                    true => !card.contains(&own_line(&record.id)),
                    false => !has_id(&card, &record.id),
                }
            });
        }
    }

    let friends = FriendRoster::load(bundle);
    // Each file's text before and after.
    let mut pages: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut desk_of = BTreeMap::new();
    for (kind, record) in &records {
        let ask = Ask::read(kind, record, &friends, redactor, now_ms);
        let kept = ask.kept_by.as_deref().and_then(|by| {
            let id = by.split('#').next().unwrap_or(by);
            find_card(bundle, id)
        });
        let kept = kept.filter(|card| match card_field(&card.text, "status").as_str() {
            "cancelled" => false,
            "done" => !ask.open,
            _ => !(ask.open && card.archived),
        });
        // Someone's edit that isn't committed yet stays theirs to commit.
        let kept = match kept {
            Some(card) => {
                let path = card.file.strip_prefix(&card.desk).unwrap_or(&card.file);
                let edited = in_git(&card.desk)? && dirty(&card.desk, path)?;
                (!edited).then_some(card)
            }
            None => None,
        };
        if let Some(card) = kept {
            let page = pages
                .entry(card.file.clone())
                .or_insert_with(|| (card.text.clone(), card.text));
            page.1 = ask.onto(&page.1);
            desk_of.insert(card.file, card.desk);
            continue;
        }
        let track = own.join(TRACK);
        let folder = if ask.open {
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

    let keep = |body: Value| {
        arc.put_migration_receipt(RECEIPT, &body)
            .map_err(|e| e.to_string())
    };
    for (file, (_, after)) in &pages {
        if let Some(desk) = desk_of.remove(file)
            && let Ok(path) = file.strip_prefix(&desk)
        {
            let path = path.to_path_buf();
            unfinished.files.insert((desk, path, hash(after)));
        }
    }
    let keys = records
        .iter()
        .map(|(kind, r)| (kind.to_string(), r.id.clone()));
    unfinished.records.extend(keys);
    keep(json!(unfinished))?;
    for (file, (before, after)) in &pages {
        write(file, before, after)?;
    }
    let mut by_desk: BTreeMap<&Path, BTreeSet<&Path>> = BTreeMap::new();
    for (desk, path, written) in &unfinished.files {
        let text = std::fs::read_to_string(desk.join(path)).unwrap_or_default();
        if hash(&text) == *written {
            by_desk.entry(desk).or_default().insert(path);
        }
    }
    for (desk, paths) in by_desk {
        commit(desk, &paths, agent)?;
    }
    keep(json!({"done": true, "at": format_iso8601_utc(now_ms), "asks": records.len()}))?;
    Ok(Some(records.len()))
}

/// The line by which a card this wrote says which record it has.
fn own_line(id: &str) -> String {
    format!("- Old record: `{id}`")
}

fn hash(text: &str) -> String {
    let digest = Sha256::digest(text);
    digest.iter().map(|b| format!("{b:02x}")).collect()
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

/// An old record, as a card says it.
struct Ask {
    id: String,
    slug: String,
    title: String,
    words: String,
    promised: Option<String>,
    who: Option<String>,
    open: bool,
    created: String,
    updated: String,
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
        let created = created_ms(body).or_else(|| record_time_ms(body));
        let created = created.unwrap_or(now_ms);
        let updated = closed_ms(body).or_else(|| record_time_ms(body));
        let updated = updated.unwrap_or(created).max(created);
        let mut more = Vec::new();
        for (label, key) in [
            ("Due", "dueAt"),
            ("Look again after", "nudgeAfter"),
            ("Kept by", "keptBy"),
            ("Last note", "latestNote"),
            ("Notes", "notes"),
            ("What came of it", "resolution"),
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
            while parts.iter().any(|p| p.row == fresh) {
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
        mark.truncate(6);
        let who = body["origin"]["friendId"].as_str();
        Self {
            id: record.id.clone(),
            slug: format!("{}-{mark}", name(&words).unwrap_or_else(|| "ask".into())),
            title: gist(&words),
            promised: promised.filter(|p| *p != words),
            words,
            who: who.map(|id| friends.identity_for_turn(id).display_name().to_string()),
            open,
            created: stamp(created),
            updated: stamp(updated),
            more,
            outcome: text("status").unwrap_or_else(|| "closed".into()),
            kept_by,
            parts,
        }
    }

    /// A card of its own.
    fn page(&self) -> String {
        let (created, updated) = (quoted(&self.created), quoted(&self.updated));
        let who = self.who.as_deref();
        let who = who.map(|who| format!("requester: {}\n", quoted(who)));
        let (status, flow) = if self.open {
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
            self.told(),
        )
    }

    /// `card` with this ask in it.
    fn onto(&self, card: &str) -> String {
        let end = line_end(card);
        let card = with_rows(card, &self.parts);
        let added = format!("\n\n## Asked earlier: {}\n\n{}", self.title, self.told());
        format!("{}{}", card.trim_end(), added.replace('\n', end))
    }

    fn told(&self) -> String {
        let mut text: String = self.words.lines().map(|l| format!("> {l}\n")).collect();
        text.push('\n');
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
            say(
                "How it ended",
                &format!("{}, {}", self.outcome, self.updated),
            );
        }
        text.push_str(&format!("{}\n", own_line(&self.id)));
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
    // 60 s: the old-asks import (#6060) 12-31, all local steps that the scheduler waits for; guess, not measured
    const STEP_LIMIT: Duration = Duration::from_secs(60);
    let mut c = git_in(desk);
    c.arg("--literal-pathspecs");
    c.args(["-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false"]);
    c.args(args).env("LC_ALL", "C");
    run_until(c, paths, STEP_LIMIT, &AtomicBool::new(false))
}

fn in_git(desk: &Path) -> Result<bool, String> {
    match git(desk, &["rev-parse", "--is-inside-work-tree"], None) {
        Ok(said) => Ok(said.trim() == "true"),
        Err(why) if why.contains("not a git repository") => Ok(false),
        Err(why) => Err(why),
    }
}

fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// Whether the file at `path` on `desk` has something that Git would commit. The path stays
/// relative: through a symlinked desk, Git takes a whole one for a file outside the repository.
fn dirty(desk: &Path, path: &Path) -> Result<bool, String> {
    let path = slashed(path);
    let said = git(desk, &["status", "--porcelain", "-uall", "--", &path], None)?;
    Ok(!said.is_empty())
}

/// Commits the files at `paths` and nothing else that is staged or changed there.
fn commit(desk: &Path, paths: &BTreeSet<&Path>, agent: &str) -> Result<(), String> {
    if !in_git(desk)? {
        return Ok(());
    }
    // They go in on stdin, since hundreds don't fit on a command line on Windows.
    let mut changed = String::new();
    for path in paths {
        if dirty(desk, path)? {
            changed.push_str(&format!("{}\0", slashed(path)));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    let listed = ["--pathspec-from-file=-", "--pathspec-file-nul"];
    git(desk, &[&["add"], &listed[..]].concat(), Some(&changed))?;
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
            let hidden = SecretRedactor::default();
            run(&self.arc, self.dir.path(), "Pip", &hidden, NOW)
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

        assert_eq!(agent.run(), Ok(Some(0)));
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
        for id in ["1764579600002-bb", "1764579600003-cc"] {
            assert!(agent.card(id).0.starts_with("earlier-asks/"), "{id}");
        }
        // Its own uncommitted card is still its author's to commit.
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
        std::fs::write(there.join("task.md"), "From 1764579600123-aa11bb, `boat`.").unwrap();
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
    fn two_machines_with_one_desk_write_the_same_card() {
        let (one, two) = (Agent::with_desk(false), Agent::with_desk(false));
        for agent in [&one, &two] {
            agent.ask("1764579600123-aa11bb", open_ask());
            assert_eq!(agent.run(), Ok(Some(1)));
        }
        let id = "1764579600123-aa11bb";
        assert_eq!(one.card(id), two.card(id));
    }
}
