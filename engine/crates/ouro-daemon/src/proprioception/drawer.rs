//! Finds out which of the agent's lessons still help. Every few hours one of them is tried:
//! [`replay`] plays a moment it is for without it, and when that goes right each time the lesson
//! goes in the drawer. It comes back by itself when the mistake does.
//!
//! A lesson is a paragraph of `psyche/TACIT.md`, read every turn, or a remark `record_feedback`
//! saved, shown when it applies ([`super::applies`]). What was found out about the first is in
//! `desk/_record/lessons`, which the agent's other copies get too. About the second it is in
//! `state/lesson-reviews` and only there, as the remark is.

mod replay;

use super::applies::turned_up;
use super::{lessons, peer_board};
use crate::{Daemon, context_budget, heart};
use ouro_arc::{day_from_ms, format_iso8601_utc, parse_iso8601_utc_ms};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{Effect, ModelRequest, ToolContext, ToolDescriptor, Trust};
use ouro_mind::LaneName;
use ouro_mind::{DeskKind, DeskRecord};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use regex::Regex;
use replay::{Models, Outcome, Stopped, quoted};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::Duration;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a lesson in the drawer is watched for, and how long one that stayed isn't tried again.
/// The first is a guess by the author of the plan for #4132, 25 December 2026. The second is the
/// same by choice of the agent building it, 1 January 2027.
const DRAWER_MS: u64 = 90 * DAY_MS;

/// How long between two lessons tried. Chosen 1 January 2027 by the agent building #4132: one
/// costs about twenty model calls, and a hundred lessons take a month. A guess.
const EVERY_MS: u64 = 6 * 60 * 60 * 1000;

/// How often the daemon looks for a mistake that came back and for a lesson to try. Chosen 1
/// January 2027 by the agent building #4132, so that a lesson is back soon after it is missed. A
/// guess.
const LOOK: Duration = Duration::from_secs(10 * 60);

/// How often a mistake comes back before its lesson says it isn't working, as #4132 asks.
const NOT_WORKING: usize = 2;

/// The most lessons the model is given to match a mistake with, in bytes. Chosen 1 January 2027 by
/// the agent building #4132, to match what `applies` and `memory_reader` give it.
const MOST_TO_READ: usize = 120_000;

/// How much of an id is shown, as in the `[said …]` marks of [`super::applies`].
const ID: usize = 12;

/// Marks this module's own diary lines, which are no news of a mistake.
const MARK: &str = "[lessons]";

/// One at a time: a tool call and the background look both change these files.
static CHANGING: Mutex<()> = Mutex::new(());

const AGAIN: &str = r#"An agent keeps the numbered lessons below. Under `new` is what was just written down after something went wrong: words of a person who corrected it, or its own note.

`again`: the lessons whose own mistake was made again there. The same thing has to have gone wrong, by the same rule; sharing a subject, a person or a tool isn't enough. A note that only repeats or rewords a lesson, with nothing that went wrong, isn't one.
`wrong`: the lessons that it says outright were never right, as when the person denies having asked for it or a fact in it proved false. Not one that merely changed, is over or has an exception.
Use the printed number before each lesson, exactly, not its position counted from one. A lesson still present can have been false from the start; it need not have gone into the drawer or been applied again. An explicit correction that denies its original factual claim belongs in `wrong`, not only `again`.

Most often both are empty. Answer with JSON alone: {"again":[3],"wrong":[]}."#;

const WRONG: &str = r#"Does `new` say outright that the lesson below was never right: that it was a mistake from the start to write it down? It doesn't when the lesson only changed, is over, has an exception or isn't what `new` is about.

Answer with JSON alone: {"wrong":false}."#;

/// What became of a lesson.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Kept,
    Drawer,
    /// It was never right.
    Wrong,
    /// It was one person's ruling, and is in the note about them.
    Moved,
}

/// What was found out about one lesson.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    text: String,
    state: State,
    why: String,
    /// It was missed or taken back once, so it isn't put away again.
    #[serde(default)]
    stays: bool,
    at_ms: u64,
    /// The model that did without it, or didn't.
    #[serde(default)]
    model: String,
    /// The heading it stood under.
    #[serde(default)]
    heading: String,
    /// When its mistake was made again.
    #[serde(default)]
    came_back: Vec<u64>,
    #[serde(default)]
    recurrence_ids: BTreeSet<String>,
    /// Old records have no protection verdict, so explicit removal fails closed.
    #[serde(default)]
    protected: Option<bool>,
    #[serde(default)]
    moved_to: String,
    #[serde(default)]
    pending_diary: Option<(u64, String)>,
}

impl Record {
    fn of(lesson: &Lesson, state: State, why: &str, now_ms: u64) -> Self {
        Self {
            text: lesson.text.clone(),
            state,
            why: why.to_owned(),
            stays: false,
            at_ms: now_ms,
            model: String::new(),
            heading: lesson.heading.clone(),
            came_back: Vec::new(),
            recurrence_ids: BTreeSet::new(),
            protected: None,
            moved_to: String::new(),
            pending_diary: None,
        }
    }

    /// Whether its mistake is still watched for.
    fn watched(&self, now_ms: u64) -> bool {
        self.state == State::Drawer && now_ms < self.at_ms.saturating_add(DRAWER_MS)
    }

    /// What a lesson that keeps failing says of itself.
    fn not_working(&self) -> Option<String> {
        let [.., before, last] = self.came_back.as_slice() else {
            return None;
        };
        (self.came_back.len() >= NOT_WORKING).then(|| {
            format!(
                "(Not working: the mistake came back on {} and {}. Fix what allows it.)",
                day_from_ms(*before),
                day_from_ms(*last)
            )
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum From {
    Tacit,
    Said,
}

impl From {
    fn records(self, root: &Path) -> PathBuf {
        root.join(match self {
            Self::Tacit => "desk/_record/lessons",
            Self::Said => "state/lesson-reviews",
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Tacit => "TACIT.md",
            Self::Said => "record_feedback",
        }
    }
}

/// A lesson the agent goes by now.
#[derive(Clone, Debug)]
struct Lesson {
    id: String,
    from: From,
    text: String,
    heading: String,
    written_ms: u64,
}

#[allow(clippy::expect_used)] // A fixed pattern; the tests run it.
static SAYS_SO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\(Not working: [^)]*\)").expect("a valid pattern"));

/// Words of a lesson that always stays. The model that sorts lessons finds those put differently.
#[allow(clippy::expect_used)] // A fixed pattern; the tests run it.
static SAFETY: LazyLock<Regex> = LazyLock::new(|| {
    let words = "password|passphrase|passcode|secret|credential|tokens?\\b|api key|private|confidential|\
        personal (?:records|data)|privacy|delet|discard|remov|destroy|reset|clos(?:e|ing)|\
        eras|wip(?:e|ing)|overwrit|force-push|rm -|money|cost|prices?\\b|pay(?:s|ing|ment\\w*)?\\b|paid|purchas|buy|bought|spen[dt]|\
        transfer|invoice|refund|bank";
    Regex::new(&format!(r"(?i)\b(?:{words})")).expect("a valid pattern")
});

/// The paragraphs of a page that can be lessons: each one that starts at the margin, and each list
/// item there with all that belongs to it.
fn paragraphs(page: &str) -> Vec<Range<usize>> {
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut open: Option<Range<usize>> = None;
    let (mut at, mut fenced, mut gap, mut waiting) = (0, false, false, false);
    for line in page.split_inclusive('\n') {
        let (start, end) = (at, at + line.trim_end().len());
        at += line.len();
        let fence = line.trim_start().starts_with("```");
        let indented = line.starts_with([' ', '\t']);
        if line.trim().is_empty() {
            gap = true;
            continue;
        }
        let heading = !fenced && line.starts_with('#');
        let goes_on = fenced
            || indented
            || (!gap && !heading && !item(line) && !waiting)
            || (fence && !gap && !heading && !waiting);
        if !goes_on || open.is_none() {
            found.extend(open.take());
            waiting = false;
        }
        if !heading {
            let begun = open.as_ref().map_or(start, |open| open.start);
            open = Some(begun..end);
        }
        waiting |= !fenced && heart::notes::waits(line);
        fenced ^= fence;
        gap = false;
    }
    found.extend(open);
    found.retain(|at| a_lesson(&page[at.clone()]));
    found
}

/// Whether `line` starts a list item.
fn item(line: &str) -> bool {
    ["- ", "* ", "+ "].iter().any(|mark| line.starts_with(mark))
        || line.split_once(' ').is_some_and(|(number, _)| {
            number
                .strip_suffix(['.', ')'])
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Not a table, a comment, a title, the start of a list, or a line that goes by itself when what it
/// waits for is over.
fn a_lesson(text: &str) -> bool {
    !text.starts_with(['|', '<'])
        && !text.starts_with("---")
        && !text.ends_with(':')
        && !text.trim().is_empty()
        && !heart::notes::waits(text)
}

/// `text` without what this module added to it.
fn plain(text: &str) -> String {
    SAYS_SO.replace_all(text, "").trim_end().replace('\r', "")
}

fn id_of(text: &str) -> String {
    let mut id = format!("{:x}", Sha256::digest(plain(text).as_bytes()));
    // unseen: a file name, never shown to anybody as the whole digest
    id.truncate(ID);
    id
}

/// The headings of a page and where each begins. What looks like one in a block of code isn't.
fn headings(page: &str) -> Vec<(usize, &str)> {
    let (mut at, mut fenced, mut found) = (0, false, Vec::new());
    for line in page.split_inclusive('\n') {
        fenced ^= line.trim_start().starts_with("```");
        if !fenced && line.starts_with('#') {
            found.push((at, line.trim_end()));
        }
        at += line.len();
    }
    found
}

/// What the heading above `at` says.
fn heading(page: &str, at: usize) -> String {
    let above = headings(page).into_iter().rfind(|(begins, _)| *begins < at);
    above.map_or_else(String::new, |(_, says)| says.to_owned())
}

/// Where the lesson `id` stands in `page`.
fn place(page: &str, id: &str) -> Option<Range<usize>> {
    let mut all = paragraphs(page).into_iter();
    all.find(|at| id_of(&page[at.clone()]) == id)
}

/// `page` without the paragraph at `at`, and without the gap it would leave.
fn without(page: &str, at: &Range<usize>) -> String {
    let (before, after) = (&page[..at.start], &page[at.end..]);
    let after = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);
    let gap = before.is_empty() || before.ends_with("\n\n") || before.ends_with("\n\r\n");
    let after = if gap {
        after.trim_start_matches(['\r', '\n'])
    } else {
        after
    };
    format!("{before}{after}")
}

/// `page` with `text` under `heading` again, or at its end when that is gone.
fn with(page: &str, heading: &str, text: &str) -> String {
    let end = if page.contains("\r\n") { "\r\n" } else { "\n" };
    let all = headings(page);
    let section = all.iter().position(|(_, says)| *says == heading);
    let next = section.and_then(|section| all.get(section + 1));
    let at = next.map_or(page.len(), |(begins, _)| *begins);
    let before = page[..at].trim_end();
    let last = before.rsplit('\n').next().unwrap_or_default();
    let between = match before {
        "" => String::new(),
        _ if item(text) && (item(last) || last.starts_with([' ', '\t'])) => end.to_owned(),
        _ => end.repeat(2),
    };
    let after = page[at..].trim_start();
    let gap = if after.is_empty() { "" } else { end };
    let text = text.replace('\n', end);
    format!("{before}{between}{text}{end}{gap}{after}")
}

/// Writes all of `text` to `path` or nothing.
fn write(root: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    ouro_arc::with_hidden_history(&root.join("state"), text, |hidden| {
        write_hidden(path, hidden)
    })
    .map_err(std::io::Error::other)?
}

fn write_hidden(path: &Path, hidden: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(path);
    std::fs::create_dir_all(dir)?;
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    new.write_all(hidden.as_bytes())?;
    if let Ok(old) = std::fs::metadata(path) {
        new.as_file().set_permissions(old.permissions())?;
    }
    new.as_file().sync_all()?;
    new.persist(path)?;
    Ok(())
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn save(root: &Path, path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    write(
        root,
        path,
        &format!("{}\n", serde_json::to_string_pretty(value)?),
    )
}

fn records(root: &Path, from: From) -> BTreeMap<String, Record> {
    let files = std::fs::read_dir(from.records(root));
    let files = files.into_iter().flatten().flatten();
    files
        .filter_map(|file| {
            let path = file.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".json")?;
            Some((id.to_owned(), read(&path)?))
        })
        .collect()
}

fn put(root: &Path, from: From, id: &str, record: &Record) -> Result<(), String> {
    let text = serde_json::to_string(record).map_err(|e| e.to_string())?;
    ouro_arc::with_hidden_history(&root.join("state"), &text, |hidden| {
        let mut record: Record = serde_json::from_str(hidden)?;
        record.why = ouro_core::cut::cut(&record.why, replay::RECEIPT); // told: the saved reason carries its cut mark
        write_hidden(
            &from.records(root).join(format!("{id}.json")),
            &format!("{}\n", serde_json::to_string_pretty(&record)?),
        )
    })
    .map_err(|e| format!("Could not write down what became of a lesson: {e}"))
    .and_then(|saved| {
        saved.map_err(|e| format!("Could not write down what became of a lesson: {e}"))
    })
}

fn tacit(root: &Path) -> Result<String, String> {
    match std::fs::read_to_string(lessons::file(root)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        page => page.map_err(|e| format!("Could not read psyche/TACIT.md: {e}")),
    }
}

/// Changes `psyche/TACIT.md` as it is this moment.
fn edit(root: &Path, change: impl FnOnce(&str) -> Option<String>) -> Result<(), String> {
    match change(&tacit(root)?) {
        Some(page) => write(root, &lessons::file(root), &page)
            .map_err(|e| format!("Could not change psyche/TACIT.md: {e}")),
        None => Ok(()),
    }
}

fn in_tacit(root: &Path) -> Vec<Lesson> {
    let page = tacit(root).unwrap_or_default();
    let found = paragraphs(&page).into_iter();
    found
        .map(|at| Lesson {
            id: id_of(&page[at.clone()]),
            from: From::Tacit,
            text: plain(&page[at.clone()]),
            heading: heading(&page, at.start),
            written_ms: 0,
        })
        .collect()
}

/// The corrections that still hold, as [`super::moments::record`] saved them.
fn said(root: &Path, now_ms: u64) -> Vec<Lesson> {
    remarks(root, now_ms, true)
}

fn remarks(root: &Path, now_ms: u64, active_only: bool) -> Vec<Lesson> {
    #[derive(Deserialize)]
    struct Remark {
        about: String,
        kind: String,
        said: String,
        did: String,
        lasts: String,
        until_ms: Option<u64>,
        #[serde(default)]
        at_ms: u64,
    }
    let files = std::fs::read_dir(root.join("state/lessons"));
    let files = files.into_iter().flatten().flatten();
    let mut all: Vec<_> = files
        .filter_map(|file| {
            let path = file.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".json")?;
            let remark: Remark = read(&path)?;
            let holds = remark.kind != "praise"
                && (!active_only
                    || (remark.lasts != "once" && remark.until_ms.is_none_or(|end| now_ms < end)));
            holds.then(|| Lesson {
                id: id.to_owned(),
                from: From::Said,
                text: format!(
                    "About {}. They said: “{}”. The agent had: {}",
                    remark.about, remark.said, remark.did
                ),
                heading: String::new(),
                written_ms: remark.at_ms,
            })
        })
        .collect();
    all.sort_by(|a: &Lesson, b| a.id.cmp(&b.id));
    all
}

/// What is known of the saved remarks, for [`super::applies`].
pub(super) struct Reviewed(BTreeMap<String, Record>);

impl Reviewed {
    pub(super) fn of(root: &Path) -> Self {
        Self(records(root, From::Said))
    }

    /// Whether the remark is still shown.
    pub(super) fn shown(&self, id: &str) -> bool {
        self.0.get(id).is_none_or(|r| r.state == State::Kept)
    }

    pub(super) fn not_working(&self, id: &str) -> Option<String> {
        self.0.get(id)?.not_working()
    }
}

/// A line for the diary. It is synced, so a saved remark is never quoted in it.
fn tell(
    root: &Path,
    now_ms: u64,
    from: From,
    id: &str,
    text: &str,
    what: &str,
) -> Result<(), String> {
    let which = match from {
        From::Tacit => text.split_whitespace().collect::<Vec<_>>().join(" "),
        From::Said => format!("[said {}]", short(id)),
    };
    let line = format!("- {} {MARK} {what} {which}", format_iso8601_utc(now_ms));
    let pending = (now_ms, what.to_owned());
    {
        let _one = lock();
        let mut record = records(root, from)
            .remove(id)
            .ok_or("The changed lesson has no saved record for its diary entry.")?;
        record.pending_diary = Some(pending.clone());
        put(root, from, id, &record)?;
    }
    let day = day_from_ms(now_ms);
    let path = root.join(format!("desk/_record/diary/{day}.md"));
    let already =
        std::fs::read_to_string(path).is_ok_and(|page| page.lines().any(|entry| entry == line));
    if !already {
        ouro_arc::with_hidden_history(&root.join("state"), &line, |hidden| {
            DeskRecord::new(root).append(DeskKind::Diary, &day, hidden)
        })
        .map_err(|e| {
            format!("The lesson changed, but its diary entry could not be protected: {e}")
        })?
        .map_err(|e| {
            format!("The lesson changed, but its diary entry could not be written: {e}")
        })?;
    }
    let _one = lock();
    if let Some(mut record) = records(root, from).remove(id)
        && record.pending_diary.as_ref() == Some(&pending)
    {
        record.pending_diary = None;
        put(root, from, id, &record)?;
    }
    Ok(())
}

fn finish_diary(root: &Path) -> Result<(), String> {
    for from in [From::Tacit, From::Said] {
        for (id, record) in records(root, from) {
            if let Some((at_ms, what)) = &record.pending_diary {
                tell(root, *at_ms, from, &id, &record.text, what)?;
            }
        }
    }
    Ok(())
}

fn short(id: &str) -> &str {
    id.get(..ID).unwrap_or(id)
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    CHANGING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes the lesson away as `record` says, unless it is gone by now.
fn take_away(root: &Path, lesson: &Lesson, record: &Record) -> Result<bool, String> {
    let _one = lock();
    take_away_locked(root, lesson, record)
}

fn take_away_locked(root: &Path, lesson: &Lesson, record: &Record) -> Result<bool, String> {
    if lesson.from == From::Said {
        put(root, lesson.from, &lesson.id, record)?;
        return Ok(true);
    }

    if place(&tacit(root)?, &lesson.id).is_none() {
        return Ok(false);
    }
    // Written down first: a lesson is never only gone. One found in both places was written back.
    let before = records(root, lesson.from).remove(&lesson.id);
    put(root, lesson.from, &lesson.id, record)?;
    let edited = edit(root, |page| {
        place(page, &lesson.id).map(|at| without(page, &at))
    });
    if edited.is_err() {
        let path = lesson
            .from
            .records(root)
            .join(format!("{}.json", lesson.id));
        let _ = match before {
            Some(before) => save(root, &path, &before),
            None => std::fs::remove_file(path),
        };
    }
    edited.map(|()| true)
}

fn apply_review(
    root: &Path,
    lesson: &Lesson,
    record: &Record,
    before: Option<&Record>,
) -> Result<bool, String> {
    let _one = lock();
    let current = records(root, lesson.from).remove(&lesson.id);
    if current.as_ref() != before {
        return Ok(false);
    }
    if record.state == State::Kept {
        put(root, lesson.from, &lesson.id, record)?;
        Ok(true)
    } else {
        take_away_locked(root, lesson, record)
    }
}

/// Puts a lesson back where it was, for good.
fn bring_back(
    root: &Path,
    from: From,
    id: &str,
    record: &mut Record,
    why: &str,
    now_ms: u64,
) -> Result<(), String> {
    let _one = lock();
    if from == From::Tacit {
        let says = record.not_working();
        edit(root, |page| {
            let text = says.map_or(record.text.clone(), |says| {
                format!("{} {says}", record.text)
            });
            (place(page, id).is_none()).then(|| with(page, &record.heading, &text))
        })?;
        if record.state == State::Moved {
            forget_ruling(root, record)?;
        }
    }
    record.state = State::Kept;
    record.stays = true;
    record.at_ms = now_ms;
    why.clone_into(&mut record.why);
    put(root, from, id, record)
}

/// What the last look knew.
#[derive(Default, Serialize, Deserialize)]
struct News {
    seen: BTreeSet<String>,
    /// When a lesson was last tried.
    #[serde(default)]
    tried_ms: u64,
    #[serde(default)]
    through_ms: u64,
}

impl News {
    fn path(root: &Path) -> PathBuf {
        root.join("state/lesson-news.json")
    }
}

/// What is written down that may say a mistake was made, by what it is known by, and where.
struct Writing {
    from: From,
    text: String,
    first_ms: u64,
    last_ms: u64,
}

fn written(root: &Path, now_ms: u64) -> Result<BTreeMap<String, Writing>, String> {
    let lessons = remarks(root, now_ms, false)
        .into_iter()
        .chain(in_tacit(root));
    let mut all: BTreeMap<_, _> = lessons
        .map(|l| {
            let at_ms = if l.written_ms == 0 {
                now_ms
            } else {
                l.written_ms
            };
            (
                l.id,
                Writing {
                    from: l.from,
                    text: l.text,
                    first_ms: at_ms,
                    last_ms: at_ms,
                },
            )
        })
        .collect();
    let through = read::<News>(&News::path(root)).map_or(now_ms, |news| {
        if news.through_ms == 0 {
            now_ms
        } else {
            news.through_ms
        }
    });
    let since = now_ms.saturating_sub(DRAWER_MS).min(through);
    // Read the drawer window and anything written during a pause since the last successful look.
    for ago in 0..=(now_ms.saturating_sub(since) / DAY_MS + 1) {
        let day = day_from_ms(now_ms.saturating_sub(ago * DAY_MS));
        let path = root.join(format!("desk/_record/diary/{day}.md"));
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Could not read diary corrections for {day}: {e}")),
        };
        let day_ms =
            parse_iso8601_utc_ms(&format!("{day}T00:00:00Z")).map_err(|e| e.to_string())?;
        let lines = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with(['#', '|']) && lessons::corrects(l) && !l.contains(MARK));
        let mut occurrences = BTreeMap::new();
        all.extend(lines.map(|line| {
            let exact = line
                .split_whitespace()
                .find_map(|word| parse_iso8601_utc_ms(word).ok());
            let first_ms = exact.unwrap_or(day_ms);
            let last_ms = exact.unwrap_or(day_ms.saturating_add(DAY_MS - 1));
            let hash = id_of(line);
            let occurrence = occurrences.entry(hash.clone()).or_insert(0usize);
            let id = if *occurrence == 0 {
                format!("diary {day} {hash}")
            } else {
                format!("diary {day} {hash}:{occurrence}")
            };
            *occurrence += 1;
            (
                id,
                Writing {
                    from: From::Tacit,
                    text: line.to_owned(),
                    first_ms,
                    last_ms,
                },
            )
        }));
    }
    Ok(all)
}

/// What a look for returned mistakes changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Heard {
    /// Lessons out of the drawer again.
    pub back: usize,
    /// Lessons that were there and didn't hold.
    pub failed: usize,
    /// Lessons that were never right.
    pub wrong: usize,
}

impl Daemon {
    /// The models a review asks, as their lanes are set now.
    fn lesson_models(&self) -> Option<Models> {
        let lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        let lanes = lanes.as_ref()?;
        let agent = &self.live_lanes().agent;
        let of = |lane: LaneName| {
            let settings = agent.lane(lane);
            let model = settings.model.as_deref().unwrap_or_default();
            let mut request = ModelRequest::new(lane.as_str(), model, Vec::new());
            request.max_tokens = settings.max_tokens;
            request.effort = settings.effort;
            request.thinking.clone_from(&settings.thinking);
            request.never_stand_in.clone_from(&agent.never_stand_in);
            (lanes.executor(lane), request)
        };
        Some(Models::new(of(LaneName::Outward), of(LaneName::Inner)))
    }

    /// What the agent's prompt in a Family chat is without `lesson`.
    fn prompt_without(
        &self,
        lesson: &Lesson,
        request: &ModelRequest,
    ) -> Vec<ouro_core::SystemBlock> {
        self.refresh_bundle();
        let version = self.versions.latest();
        let mut bundle = version.bundle.clone();
        for file in &mut bundle.psyche {
            if let Some(at) = place(&file.content, &lesson.id)
                && file.name == "TACIT.md"
            {
                file.content = without(&file.content, &at);
            }
        }
        let budget = context_budget(&request.model, request.max_tokens, &bundle.agent.context);
        let instructions = version.instructions(&self.instructions, Trust::Family);
        let input = ouro_mind::PromptInput::new(&bundle, instructions, Vec::new(), &[], budget);
        ouro_mind::prompt::assemble_cache_friendly(&input.for_trust(Trust::Family)).system
    }

    /// Whether this copy of the agent tries the lessons all its copies share.
    fn tries_shared_lessons(&self) -> bool {
        use heart::copies::{Turn, turn_of};
        let turn = turn_of(self.copies(), self.bundle().root(), "lessons");
        matches!(turn, Turn::Alone | Turn::First)
    }

    /// Tries the next lesson that is due, if any is, and does with it what comes of that. The
    /// answer is its text and what was found.
    ///
    /// # Errors
    /// When the model couldn't be asked or a file couldn't be changed. It is tried again later.
    pub fn try_a_lesson(&self) -> Result<Option<(String, String)>, String> {
        let now_ms = self.clock().now_ms();
        let root = self.bundle().root().to_path_buf();
        finish_diary(&root)?;
        let Some(models) = self.lesson_models() else {
            return Ok(None);
        };
        let mut due = Vec::new();
        let shared = self.tries_shared_lessons().then(|| in_tacit(&root));
        let all = (shared.into_iter().flatten()).chain(said(&root, now_ms));
        let known = [From::Tacit, From::Said].map(|from| records(&root, from));
        for lesson in all {
            let record = known[lesson.from as usize].get(&lesson.id).cloned();
            match record {
                _ if SAFETY.is_match(&lesson.text) => {}
                None => due.push((0, lesson, None)),
                Some(mut record) if record.state != State::Kept => {
                    if lesson.from == From::Tacit {
                        let why = "It was written into TACIT.md again.";
                        bring_back(&root, lesson.from, &lesson.id, &mut record, why, now_ms)?;
                    }
                }
                Some(record) if record.stays || record.at_ms + DRAWER_MS > now_ms => {}
                Some(record) => due.push((record.at_ms, lesson, Some(record))),
            }
        }
        // The sort keeps the order of the page for those never tried.
        due.sort_by_key(|(at_ms, ..)| *at_ms);
        let Some((_, lesson, before)) = due.into_iter().next() else {
            return Ok(None);
        };
        let found = self.try_this(&root, &models, &lesson, now_ms);
        let verdict = match &found {
            Ok(record) => match record.state {
                State::Kept if record.stays => "always stays",
                State::Kept => "kept",
                State::Drawer => "drawer",
                State::Moved => "moved",
                State::Wrong => "wrong",
            },
            Err(_) => "not asked",
        };
        let used = models.used();
        self.telemetry_sink().emit(
            TelemetryEvent::new("lessons", "tried", Level::Info, now_ms)
                .attr("from", lesson.from.name())
                .attr("verdict", verdict)
                .attr("calls", used.calls)
                .attr("input_tokens", used.input_tokens)
                .attr("output_tokens", used.output_tokens),
        );
        let mut record = found?;
        record.model.clone_from(&models.agent.1.model);
        if let Some(before) = &before {
            record.came_back.clone_from(&before.came_back);
            record.recurrence_ids.clone_from(&before.recurrence_ids);
        }
        if !apply_review(&root, &lesson, &record, before.as_ref())? {
            return Ok(Some((
                lesson.text,
                "The lesson changed while being reviewed; its newer state was kept.".into(),
            )));
        }
        if record.state != State::Kept {
            let what = match record.state {
                State::Moved => {
                    "moved one person's ruling from psyche/TACIT.md to the note about them:"
                }
                _ => {
                    "put a lesson in the drawer, since replays without it went right. `lesson_drawer` takes it back:"
                }
            };
            tell(&root, now_ms, lesson.from, &lesson.id, &lesson.text, what)?;
        }
        Ok(Some((lesson.text, record.why)))
    }

    fn try_this(
        &self,
        root: &Path,
        models: &Models,
        lesson: &Lesson,
        now_ms: u64,
    ) -> Result<Record, String> {
        let mut protected = None;
        let record = |state, why: &str, protected| {
            let mut record = Record::of(lesson, state, why, now_ms);
            record.protected = protected;
            record
        };
        let sorted = match replay::sort(models, &lesson.text) {
            Ok(sorted) => sorted,
            Err(Stopped::Unclear) => {
                return Ok(record(
                    State::Kept,
                    "The model couldn't say what it is about.",
                    protected,
                ));
            }
            Err(Stopped::Model(why)) => return Err(why),
        };
        if sorted.topic.trim() != "other" {
            let why = format!("It is about {}, and those stay.", sorted.topic.trim());
            let mut record = record(State::Kept, &why, Some(true));
            record.stays = true;
            return Ok(record);
        }
        protected = Some(false);
        if lesson.from == From::Tacit
            && let Some(friend) = ruled(root, &lesson.text, &sorted.ruling_of)
        {
            note_down(root, &friend, &lesson.text, now_ms)?;
            let mut moved = record(
                State::Moved,
                &format!("It is a ruling, now in the note friend-{friend}."),
                protected,
            );
            moved.moved_to = friend;
            return Ok(moved);
        }
        if sorted.needs_context != Some(false) {
            return Ok(record(
                State::Kept,
                "This lesson supplies a local fact or convention; replays cannot prove it is known without the lesson.",
                protected,
            ));
        }
        let tools = self.tool_descriptors().map_err(|e| e.to_string())?;
        let system = self.prompt_without(lesson, &models.agent.1);
        match replay::review(models, &lesson.text, &system, &tools) {
            Ok(Outcome::Unneeded { by_code }) => Ok(record(
                State::Drawer,
                &format!(
                    "{} replays without it went right, judged by {}.",
                    replay::REPLAYS,
                    if by_code { "code" } else { "a model" }
                ),
                protected,
            )),
            Ok(Outcome::Needed { replay, why }) => Ok(record(
                State::Kept,
                &format!("Replay {replay} without it went wrong. {why}"),
                protected,
            )),
            Ok(Outcome::NeedsContext { why }) => Ok(record(
                State::Kept,
                &format!(
                    "The right action needs a fact or convention the replay cannot establish without this lesson. {why}"
                ),
                protected,
            )),
            Ok(Outcome::NoCase { why }) => Ok(record(
                State::Kept,
                &format!("No moment could be written that shows whether it is needed. {why}"),
                protected,
            )),
            Err(Stopped::Unclear) => Ok(record(
                State::Kept,
                "No moment could be written that shows whether it is needed.",
                protected,
            )),
            Err(Stopped::Model(why)) => Err(why),
        }
    }

    /// Reads what was written down since the last look, and brings back each lesson whose mistake
    /// was made again. The first look only learns what is there.
    ///
    /// # Errors
    /// When the model couldn't be asked or a file couldn't be changed. It is read again later.
    pub fn hear_of_mistakes(&self) -> Result<Heard, String> {
        let now_ms = self.clock().now_ms();
        let root = self.bundle().root().to_path_buf();
        finish_diary(&root)?;
        let path = News::path(&root);
        let Some(mut news) = read::<News>(&path) else {
            let seen = written(&root, now_ms)?.into_keys().collect();
            let first = News {
                seen,
                tried_ms: 0,
                through_ms: now_ms,
            };
            save(&root, &path, &first).map_err(|e| format!("Could not save what was read: {e}"))?;
            return Ok(Heard::default());
        };
        let mut all = written(&root, now_ms)?;
        all.retain(|id, _| !news.seen.contains(id));
        let new_ids: Vec<_> = all.keys().cloned().collect();
        // What all copies share is read by one of them. A lesson that is back is no news.
        let mine = self.tries_shared_lessons();
        let known = records(&root, From::Tacit);
        all.retain(|id, writing| writing.from == From::Said || (mine && !known.contains_key(id)));
        let new = all;
        let mut heard = Heard::default();
        if !new.is_empty() {
            let Some(models) = self.lesson_models() else {
                return Ok(heard);
            };
            heard = hear(&root, &models, &new, now_ms)?;
        }
        let now = written(&root, now_ms)?;
        // What was written meanwhile is still new.
        news.seen.extend(new_ids);
        news.seen.extend(records(&root, From::Tacit).into_keys());
        news.seen.retain(|id| now.contains_key(id));
        news.through_ms = now_ms;
        save(&root, &path, &news).map_err(|e| format!("Could not save what was read: {e}"))?;
        Ok(heard)
    }
}

/// The one person whose ruling `text` is, when it names them and nobody else the agent knows.
fn ruled(root: &Path, text: &str, name: &str) -> Option<String> {
    let first = |name: &str| {
        name.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_lowercase()
    };
    let (name, text) = (first(name), text.to_lowercase());
    if name.is_empty() {
        return None;
    }
    let mut named = BundleFriends::new(root).records();
    named.retain(|f| !peer_board::is_agent(f) && turned_up(&text, &first(&f.name)).is_some());
    match named.as_slice() {
        [one] if first(&one.name) == name => Some(one.id.clone()),
        _ => None,
    }
}

/// Adds `text` to the note about `friend`, in its own words.
fn note_down(root: &Path, friend: &str, text: &str, now_ms: u64) -> Result<(), String> {
    let desk = DeskRecord::new(root);
    let name = format!(
        "friend-{}",
        friend.strip_prefix("friend-").unwrap_or(friend)
    );
    let text = text.trim_start_matches(['-', '*', '+', ' ']);
    let path = root.join(format!("desk/_record/notes/{name}.md"));
    match std::fs::read_to_string(path) {
        Ok(note) if !ruling_entries(&note.replace("\r\n", "\n"), text).is_empty() => {
            return Ok(());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Could not read the person's note: {e}")),
    }
    let line = format!("- {}, from TACIT.md: {text}", day_from_ms(now_ms));
    let added = ouro_arc::with_hidden_history(&root.join("state"), &line, |hidden| {
        desk.append(DeskKind::Notes, &name, hidden)
    })
    .map_err(|e| format!("Could not protect the person's note: {e}"))?;
    added.map(|_| ()).map_err(|e| e.to_string())
}

#[allow(clippy::expect_used)] // A fixed pattern; the tests run it.
static NOTE_ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^- \d{4}-\d{2}-\d{2}(?:, from TACIT\.md)?: ").expect("a valid pattern")
});

/// Exact dated entries, including a ruling already recorded before its move from TACIT.
fn ruling_entries(note: &str, text: &str) -> Vec<Range<usize>> {
    let mut prefixes = NOTE_ENTRY.find_iter(note).peekable();
    let mut entries = Vec::new();
    while let Some(prefix) = prefixes.next() {
        let end = prefixes.peek().map_or(note.len(), |next| next.start());
        if note[prefix.end()..end].trim_end_matches('\n') == text {
            entries.push(prefix.start()..prefix.end() + text.len());
        }
    }
    entries
}

/// Matches `new` with the lessons there are, and does what follows.
fn hear(
    root: &Path,
    models: &Models,
    new: &BTreeMap<String, Writing>,
    now_ms: u64,
) -> Result<Heard, String> {
    let mut heard = Heard::default();
    let mut ordered: Vec<_> = new.iter().collect();
    ordered.sort_by_key(|(_, writing)| writing.first_ms);
    for (event, writing) in ordered {
        let one = BTreeMap::from([(event.clone(), writing.text.clone())]);
        let found = hear_one(
            root,
            models,
            &one,
            event,
            writing.first_ms,
            writing.last_ms,
            now_ms,
        )?;
        heard.back += found.back;
        heard.failed += found.failed;
        heard.wrong += found.wrong;
    }
    Ok(heard)
}

fn hear_one(
    root: &Path,
    models: &Models,
    new: &BTreeMap<String, String>,
    event: &str,
    first_ms: u64,
    last_ms: u64,
    now_ms: u64,
) -> Result<Heard, String> {
    #[derive(Deserialize)]
    struct Matched {
        again: Vec<usize>,
        #[serde(default)]
        wrong: Vec<usize>,
    }
    #[derive(Deserialize)]
    struct Agreed {
        wrong: bool,
    }
    let mut all = Vec::new();
    for from in [From::Tacit, From::Said] {
        let away = records(root, from).into_iter();
        all.extend(
            away.filter(|(_, r)| {
                (r.state == State::Drawer
                    && first_ms < r.at_ms.saturating_add(DRAWER_MS)
                    && last_ms >= r.at_ms)
                    || r.state == State::Moved
            })
            .map(|(id, r)| Lesson {
                id,
                from,
                text: r.text,
                heading: r.heading,
                written_ms: r.at_ms,
            }),
        );
    }
    let gone: BTreeSet<_> = all.iter().map(|l| l.id.clone()).collect();
    let reviewed = Reviewed::of(root);
    let mut now = in_tacit(root);
    now.extend(said(root, now_ms));
    now.retain(|l| {
        !new.contains_key(&l.id)
            && !gone.contains(&l.id)
            && (l.from == From::Tacit || reviewed.shown(&l.id))
    });
    all.extend(now);
    let mut room = MOST_TO_READ;
    let fit = all.iter().take_while(|lesson| {
        let fits = room.checked_sub(lesson.text.len());
        room = fits.unwrap_or(0);
        fits.is_some()
    });
    let fit = fit.count();
    // unseen: those in the drawer go first, and the rest are in front of the agent anyway
    all.truncate(fit);
    if all.is_empty() {
        return Ok(Heard::default());
    }
    let mut lines = String::new();
    for (n, lesson) in all.iter().enumerate() {
        let text = lesson.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = writeln!(lines, "{n} | {text}");
    }
    let new = quoted(
        "new",
        &new.values().cloned().collect::<Vec<_>>().join("\n\n"),
    );
    let matched = models.ask::<Matched>(AGAIN, &format!("{}\n\n{new}", quoted("lessons", &lines)));
    let matched = match matched {
        Ok(matched) => matched,
        Err(Stopped::Unclear) => return Ok(Heard::default()),
        Err(Stopped::Model(why)) => return Err(why),
    };
    let mut heard = Heard::default();
    let picked = |picks: Vec<usize>| {
        let picks: BTreeSet<usize> = picks.into_iter().collect();
        let of = picks.into_iter().filter_map(|n| all.get(n)).cloned();
        of.collect::<Vec<_>>()
    };
    let mut wrong = BTreeSet::new();
    for lesson in picked(matched.wrong) {
        if SAFETY.is_match(&lesson.text) {
            continue;
        }
        let known = records(root, lesson.from).remove(&lesson.id);
        if known.as_ref().is_some_and(|r| r.protected == Some(true)) {
            continue;
        }
        let sorted = replay::sort(models, &lesson.text);
        let sorted = match sorted {
            Ok(sorted) => sorted,
            Err(Stopped::Unclear) => continue,
            Err(Stopped::Model(why)) => return Err(why),
        };
        if sorted.topic.trim() != "other" {
            continue;
        }
        let text = format!("{}\n\n{new}", quoted("lesson", &lesson.text));
        let agreed = match models.ask::<Agreed>(WRONG, &text) {
            Ok(agreed) => agreed.wrong,
            Err(Stopped::Unclear) => false,
            Err(Stopped::Model(why)) => return Err(why),
        };
        if agreed {
            never_right(root, &lesson, "A later correction says so.", now_ms)?;
            wrong.insert(lesson.id.clone());
            heard.wrong += 1;
        }
    }
    for lesson in picked(matched.again) {
        if wrong.contains(&lesson.id) {
            continue;
        }
        if records(root, lesson.from)
            .get(&lesson.id)
            .is_some_and(|r| r.state == State::Moved)
        {
            continue;
        }
        let away = gone.contains(&lesson.id);
        if again(root, &lesson, event, now_ms)? {
            heard.back += usize::from(away);
            heard.failed += usize::from(!away);
        }
    }
    Ok(heard)
}

/// The mistake `lesson` is about was made again. A correction is counted only once.
fn again(root: &Path, lesson: &Lesson, event: &str, now_ms: u64) -> Result<bool, String> {
    let (from, id) = (lesson.from, &lesson.id);
    let mut record = (records(root, from).remove(id))
        .unwrap_or_else(|| Record::of(lesson, State::Kept, "", now_ms));
    let away = record.state != State::Kept;
    if !record.recurrence_ids.insert(event.to_owned()) {
        return Ok(false);
    }
    record.came_back.push(now_ms);
    if away {
        bring_back(
            root,
            from,
            id,
            &mut record,
            "Its mistake came back.",
            now_ms,
        )?;
        let what = "took a lesson out of the drawer, since its mistake came back:";
        tell(root, now_ms, from, id, &lesson.text, what)?;
        return Ok(true);
    }
    record.stays = true;
    "Its mistake was made again with the lesson there.".clone_into(&mut record.why);
    let _one = lock();
    if from == From::Tacit
        && let Some(says) = record.not_working()
    {
        edit(root, |page| {
            let at = place(page, id)?;
            let text = SAYS_SO.replace_all(&page[at.clone()], "");
            let (before, after) = (&page[..at.start], &page[at.end..]);
            Some(format!("{before}{} {says}{after}", text.trim_end()))
        })?;
    }
    put(root, from, id, &record)?;
    drop(_one);
    if record.not_working().is_some() {
        let what =
            "a lesson isn't working, since its mistake keeps coming back. Fix what allows it:";
        tell(root, now_ms, from, id, &lesson.text, what)?;
    }
    Ok(true)
}

/// Drops a lesson that was a mistake to keep, and says so.
fn never_right(root: &Path, lesson: &Lesson, why: &str, now_ms: u64) -> Result<(), String> {
    let before = records(root, lesson.from).remove(&lesson.id);
    if let Some(moved) = before.as_ref().filter(|r| r.state == State::Moved) {
        forget_ruling(root, moved)?;
    }
    let mut record = Record::of(lesson, State::Wrong, why, now_ms);
    record.protected = Some(false);
    if take_away(root, lesson, &record)? || records(root, lesson.from).contains_key(&lesson.id) {
        let _one = lock();
        put(root, lesson.from, &lesson.id, &record)?;
    }
    let what = format!("dropped a lesson that was never right. {why} It said:");
    tell(root, now_ms, lesson.from, &lesson.id, &lesson.text, &what)
}

fn forget_ruling(root: &Path, record: &Record) -> Result<(), String> {
    if record.moved_to.is_empty() {
        return Err(
            "The moved ruling has no saved destination. Correct it in the person's note.".into(),
        );
    }
    let name = record
        .moved_to
        .strip_prefix("friend-")
        .unwrap_or(&record.moved_to);
    let path = root.join(format!("desk/_record/notes/friend-{name}.md"));
    let note = std::fs::read_to_string(&path)
        .map_err(|e| format!("Could not read the moved ruling: {e}"))?;
    let text = record.text.trim_start_matches(['-', '*', '+', ' ']);
    let mut normalized = note.replace("\r\n", "\n");
    let entries = ruling_entries(&normalized, text);
    if entries.is_empty() {
        return Err("The moved ruling has changed. Correct it in the person's note.".into());
    }
    let end = if note.contains("\r\n") { "\r\n" } else { "\n" };
    for mut entry in entries.into_iter().rev() {
        entry.end += usize::from(normalized[entry.end..].starts_with('\n'));
        normalized.replace_range(entry, "");
    }
    let note = normalized.replace('\n', end);
    write(root, &path, &note).map_err(|e| format!("Could not remove the moved ruling: {e}"))
}

pub(crate) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "lesson_drawer",
        "Lists the lessons you no longer go by: those in the drawer because replays went right without them, those that were never right, and rulings moved to the note about a person. Also names lessons that aren't working. Call it without fields to list. A lesson in the drawer comes back by itself if its mistake does within 90 days; `take_back` returns one now. Own or Family trust.",
        json!({
            "type": "object",
            "properties": {
                "take_back": {"type": "string", "description": "Id from the list of a lesson to go by again. It stays from then on."},
                "never_right": {"type": "string", "description": "Id, or the exact words in TACIT.md, of a lesson that was a mistake to write down. It is dropped and the diary says so. Not for one that only changed."},
                "why": {"type": "string", "description": "For `never_right`: what shows that it was never right."}
            }
        }),
    )
    .with_effect(Effect::Write, false)
    .in_chat()
    .refusing_guests()
}

/// Runs the tool [`descriptor`] describes.
pub(crate) fn open(
    root: &Path,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<String, String> {
    ctx.needs_own("lesson_drawer")?;
    finish_diary(root)?;
    let field = |name: &str| {
        input[name]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let known = || {
        let of = |from| {
            records(root, from)
                .into_iter()
                .map(move |(id, r)| (from, id, r))
        };
        [From::Tacit, From::Said].into_iter().flat_map(of)
    };
    // Six letters are enough to tell lessons apart, and no slip of a word or two.
    let is = |id: &str, asked: &str| asked.len() >= 6 && id.starts_with(asked);
    let none = |asked: &str| {
        format!("No lesson has the id `{asked}`. Call lesson_drawer without fields to see them.")
    };
    match (field("take_back"), field("never_right")) {
        (Some(_), Some(_)) => Err("Give `take_back` or `never_right`, not both.".into()),
        (Some(asked), None) => {
            let mut away = known().filter(|(_, id, r)| r.state != State::Kept && is(id, asked));
            let (from, id, mut record) = away.next().ok_or_else(|| none(asked))?;
            bring_back(root, from, &id, &mut record, "You took it back.", now_ms)?;
            tell(root, now_ms, from, &id, &record.text, "took back a lesson:")?;
            Ok(match from {
                From::Tacit => "It is in psyche/TACIT.md again, and stays.".into(),
                From::Said => "It is shown again when it applies, and stays.".into(),
            })
        }
        (None, Some(asked)) => {
            let why = field("why").ok_or("Say in `why` what shows that it was never right.")?;
            let asked = asked
                .strip_prefix("[said ")
                .map_or(asked, |id| id.trim_end_matches(']'));
            let words = id_of(asked);
            let away = known().filter(|(_, _, r)| r.state != State::Kept);
            let away = away.map(|(from, id, r)| Lesson {
                id,
                from,
                text: r.text,
                heading: r.heading,
                written_ms: r.at_ms,
            });
            let mut all = in_tacit(root)
                .into_iter()
                .chain(said(root, now_ms))
                .chain(away);
            let lesson = all
                .find(|l| is(&l.id, asked) || l.id == words)
                .ok_or_else(|| none(asked))?;
            if SAFETY.is_match(&lesson.text) {
                return Err("Lessons about passwords, deleting and money stay. If this one is wrong, correct its words where it is.".into());
            }
            let reviewed = records(root, lesson.from).remove(&lesson.id);
            if reviewed.as_ref().is_none_or(|r| r.protected != Some(false)) {
                return Err("This lesson has no unprotected review. Correct its words where it is; call lesson_drawer without fields to see reviewed lessons.".into());
            }
            let why = redactor.redact(&why.split_whitespace().collect::<Vec<_>>().join(" "));
            // The diary is synced, and a reason for a private remark can quote it.
            let why = match lesson.from {
                From::Tacit => why,
                From::Said => "You said so.".into(),
            };
            never_right(root, &lesson, &why, now_ms)?;
            Ok("Dropped, and the diary says so.".into())
        }
        (None, None) => Ok(redactor.redact(&list(known(), now_ms, ctx.trust == Trust::Own))),
    }
}

fn list(known: impl Iterator<Item = (From, String, Record)>, now_ms: u64, alone: bool) -> String {
    let mut shelves: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut private = 0;
    for (from, id, record) in known {
        let shelf = match record.state {
            State::Drawer if record.watched(now_ms) => 0,
            State::Drawer => 1,
            State::Moved => 2,
            State::Wrong => 3,
            State::Kept if record.not_working().is_some() => 4,
            State::Kept => continue,
        };
        if from == From::Said && !alone {
            private += 1;
            continue;
        }
        let text = record.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let day = day_from_ms(record.at_ms);
        let line = format!("- `{}` since {day}: {text} ({})", short(&id), record.why);
        shelves.entry(shelf).or_default().push(line);
    }
    const TITLES: [&str; 5] = [
        "In the drawer, and back by itself if the mistake is:",
        "Gone after 90 days in the drawer without the mistake:",
        "Moved to the note about the person who ruled it:",
        "Never right:",
        "Still there but not working, so fix what allows the mistake:",
    ];
    let mut text: Vec<String> = (shelves.into_iter())
        .map(|(at, lines)| format!("{}\n{}", TITLES[at], lines.join("\n")))
        .collect();
    if private > 0 {
        text.push(format!(
            "{private} more came from what somebody said in a chat. You see those when you call this on your own, as in your heartbeat."
        ));
    }
    if text.is_empty() {
        return "The drawer is empty: you go by every lesson you have.".into();
    }
    text.join("\n\n")
}

/// Looks every little while, for as long as the daemon runs.
pub(crate) fn spawn(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let _ = std::thread::Builder::new()
        .name("ouro-lessons".into())
        .spawn(move || {
            while !crate::senses::events::wait_stopped(&stop, LOOK) {
                look(&daemon);
            }
        });
}

fn look(daemon: &Daemon) {
    let waits = || {
        (daemon.sense_host())
            .is_some_and(|host| host.someone_waits(heart::scheduler::PERSON_FIRST_MS))
    };
    if daemon.is_paused() || waits() {
        return;
    }
    let failed = |why: &str| {
        let event =
            TelemetryEvent::new("lessons", "not_tried", Level::Warn, daemon.clock().now_ms());
        daemon
            .telemetry_sink()
            .emit(event.attr("why", daemon.redactor().redact(why)));
    };
    if let Err(why) = daemon.hear_of_mistakes() {
        return failed(&why);
    }
    let path = News::path(daemon.bundle().root());
    let Some(mut news) = read::<News>(&path) else {
        return;
    };
    let now_ms = daemon.clock().now_ms();
    if now_ms < news.tried_ms.saturating_add(EVERY_MS) {
        return;
    }
    match daemon.try_a_lesson() {
        Ok(None) => {}
        Ok(Some(_)) => {
            news.tried_ms = now_ms;
            if let Err(why) = save(daemon.bundle().root(), &path, &news) {
                failed(&format!("Could not save when a lesson was tried: {why}"));
            }
        }
        Err(why) => failed(&why),
    }
}

#[cfg(test)]
mod tests;
