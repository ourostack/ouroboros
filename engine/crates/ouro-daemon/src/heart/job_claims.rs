//! Keeps a handed-off job's claims on GitHub issues alive while the job gets things done, so an
//! issue it works on never looks free, and lets go of them once it has stopped.
//!
//! A claim runs out two hours after it was made or renewed. `gh ouro-pr` keeps one and, for a
//! command of a job, notes what it did in the file that [`NOTES`] names: one line for each claim,
//! renewal, note or release. That file says which claims are the job's. One it didn't make, or that
//! somebody else has renewed since under the same name, is never touched.
//!
//! [`pass`] looks at those claims from time to time, and [`decide`] says what to do with one. Time
//! alone never renews a claim: the job has to have finished a step since, or a command it waits for
//! has to have printed something new. What the job is told is read by its next step ([`news`]).

use crate::heart::hand_off::{self, Standing};
use ouro_arc::{
    ArcStore, JobMonitor, JobStatus, ScheduledTask, format_iso8601_utc, parse_iso8601_utc_ms,
};
use ouro_core::{ContentBlock, Message};
use ouro_hands::jobs::CLAIM_NOTES as NOTES;
use ouro_mind::now::NEWS_PREFIX;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
/// How old a claim is before it is renewed. `gh ouro-pr` renews only in a claim's last hour.
/// 65 min: the agent on #6897, 2027-01-02, leaves 55 minutes for a busy Mac; measured: one call took
/// up to 2 minutes there
const DUE: u64 = 65 * MINUTE;
/// How soon a claim that couldn't be read or renewed is tried again.
/// 10 min: the agent on #6897, 2027-01-02, five tries before the claim runs out; a guess
const AGAIN: u64 = 10 * MINUTE;
/// Renewals in a row for a job that shows nothing: no commit, push or note.
/// 2, so about four hours from the claim: the agent on #6897, 2027-01-02; measured: the longest such
/// stretch in 37 jobs of the days before was 1.7 hours, and 2.8 without counting notes
const MOST_UNSHOWN: usize = 2;
/// How long a command that prints nothing new is taken to work, within its own time limit.
/// 2 h: the agent on #6897, 2027-01-02; measured: of 169 commands, none that worked in silence took
/// longer than 97 minutes
const SILENT: u64 = 2 * HOUR;
/// The longest a claim is held by what a sleeping job waits for, before it has to be said again.
/// 24 h: the agent on #6897, 2027-01-02; measured: three in four of our jobs' own wakes come sooner
const LONGEST_WAIT: u64 = 24 * HOUR;
/// A job due to wake at a time has this long to finish its first step before its claim runs out.
/// 30 min: the agent on #6897, 2027-01-02, a guess
const WAKES_WITHIN: u64 = 30 * MINUTE;
/// How often the claims are looked at. Most looks read only local files.
/// 1 min: the agent on #6897, 2027-01-02, a guess
const EVERY: u64 = MINUTE;
/// Longest one call of `gh` may take.
/// 10 min: the agent on #6897, 2027-01-02, five times the slowest one measured
const GH_LIMIT: Duration = Duration::from_secs(600);
/// How much of a command's output is read to see whether it printed something new.
/// 4 MB: the agent on #6897, 2027-01-02, a guess
const MOST_OUTPUT: u64 = 4_000_000;

/// How long the notes of a job that has ended are kept.
/// 7 days: the agent on #6897, 2027-01-02, for somebody who asks what became of a claim; a guess
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Runs `gh ouro-pr` with these arguments for the job whose notes are in this file.
type Gh<'a> = &'a dyn Fn(&[&str], &Path) -> Result<String, String>;

/// A claim of the job's that stands by its own notes.
#[derive(Debug, Clone, Default, PartialEq)]
struct Claim {
    issue: String,
    name: String,
    /// When it was last made or renewed.
    at_ms: u64,
    /// When the job itself last did anything with it.
    by_job_ms: u64,
    /// How often the job did.
    uses: usize,
    /// The commits that made and renewed it.
    links: HashSet<String>,
    /// When the daemon renewed it.
    renewed: Vec<u64>,
    /// What the job has it say.
    says: String,
}

/// What is kept of a claim between two looks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    next_ms: u64,
    /// When the job last showed something for it, and by which call.
    shown_ms: u64,
    shown: String,
    /// How far each command's output was read.
    read: BTreeMap<String, u64>,
    /// The daemon has the claim say that it waits, until then.
    waits_ms: u64,
    /// Nothing more is done with it unless the job claims it again after this.
    over_ms: u64,
    /// The job was told that it isn't renewed any more.
    told: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    claims: BTreeMap<String, Kept>,
    /// What the job has yet to be told.
    tell: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Do {
    Nothing,
    Renew,
    /// Say what it waits for, and until when.
    Wait(String, u64),
    Release,
    /// Stop looking after it, without a word.
    Leave,
}

/// What a sleeping job waits for, as far as its claim is concerned.
#[derive(Debug, Default, PartialEq)]
struct Sleep {
    /// An open issue, pull request or run that a waiting command names, and when the command ends.
    thing: Option<(String, u64)>,
    /// When it is next due to wake by itself.
    due_ms: Option<u64>,
    /// A command of its own printed something new since the last look.
    prints: bool,
    /// One prints nothing, and hasn't run for too long yet.
    silent: bool,
}

#[derive(Debug, PartialEq)]
enum State {
    /// It works, and finished its last step then.
    Works(u64),
    Sleeps(Sleep),
    /// It waits for a word from whoever asked for it.
    Asks,
    Ended,
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(c) => out.push(c),
                None => {}
            },
            c => out.push(c),
        }
    }
    out
}

/// The claims that stand by `notes`. A line is, parted by tabs: the time in seconds, what was done
/// (`claimed`, `renewed`, `says`, `released`), the issue's link, the name on the claim, the commit's
/// link, who did it (`job` or `daemon`) and what the claim says, with `\n` for a new line.
fn claims(notes: &str) -> Vec<Claim> {
    let mut all: Vec<Claim> = Vec::new();
    for line in notes.lines() {
        let part: Vec<&str> = line.split('\t').collect();
        let [at, did, issue, name, link, by, rest @ ..] = &part[..] else {
            continue;
        };
        let Ok(at_ms) = at.parse::<u64>().map(|s| s.saturating_mul(1_000)) else {
            continue;
        };
        if !issue.starts_with("https://github.com/") || name.is_empty() {
            continue;
        }
        let by_job = *by != "daemon";
        let at = all.iter().position(|c| c.issue == *issue);
        match *did {
            "released" => {
                if let Some(at) = at {
                    all.remove(at);
                }
                continue;
            }
            "claimed" | "renewed" => {
                let at = at.filter(|at| all[*at].name == *name).unwrap_or_else(|| {
                    all.retain(|c| c.issue != *issue);
                    all.push(Claim {
                        issue: (*issue).into(),
                        name: (*name).into(),
                        ..Claim::default()
                    });
                    all.len() - 1
                });
                let claim = &mut all[at];
                claim.at_ms = at_ms;
                claim.links.insert((*link).into());
                if !by_job {
                    claim.renewed.push(at_ms);
                }
            }
            "says" => {
                if let Some(claim) = at.map(|at| &mut all[at]).filter(|c| c.name == *name)
                    && by_job
                {
                    claim.says = unescape(rest.first().unwrap_or(&""));
                }
            }
            _ => continue,
        }
        if by_job && let Some(claim) = all.iter_mut().find(|c| c.issue == *issue) {
            claim.by_job_ms = at_ms;
            claim.uses += 1;
        }
    }
    all
}

impl Claim {
    /// Whether the name on it is the job's: its brief gives it, or the job went on using it. A job
    /// can also claim an issue for the worker it then starts.
    fn is_own(&self, brief: &str) -> bool {
        let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        let mut words = brief.split(|c| !part(c)).map(|w| w.trim_matches('.'));
        self.uses > 1 || words.any(|w| w == self.name)
    }

    /// Whether the job has it say what it waits for.
    fn waits_by_itself(&self) -> bool {
        self.says.contains("Look again by:")
    }

    /// Renewals since the job last showed something for it.
    fn unshown(&self, kept: &Kept) -> usize {
        let since = self.by_job_ms.max(kept.shown_ms);
        self.renewed.iter().filter(|at| **at > since).count()
    }
}

/// What to do with `claim` now. Whether somebody else has it is looked up before it is done.
fn decide(claim: &Claim, kept: &Kept, own: bool, state: &State, now_ms: u64) -> Do {
    let old = now_ms >= claim.at_ms.saturating_add(DUE);
    let waiting = kept.waits_ms > now_ms;
    let say = |what: &str, until_ms: u64| {
        // What the job has it say about a wait is the job's. A name that may be a worker's is too.
        if !own || waiting || claim.waits_by_itself() {
            return Do::Nothing;
        }
        Do::Wait(
            what.into(),
            until_ms.min(now_ms.saturating_add(LONGEST_WAIT)),
        )
    };
    match state {
        // One that says what it waits for ends by itself, and the work may go on after.
        State::Ended if own && !claim.waits_by_itself() => Do::Release,
        State::Ended => Do::Leave,
        // A claim that waited ends with its wait, so it is renewed as soon as the job has gone on.
        State::Works(moved_ms) if (old || kept.waits_ms > 0) && *moved_ms > claim.at_ms => {
            Do::Renew
        }
        State::Works(_) => Do::Nothing,
        _ if !old => Do::Nothing,
        // Asked once. Nobody may ever answer, and then the issue is free again.
        State::Asks if kept.waits_ms > 0 => Do::Nothing,
        State::Asks => say(
            "a person: whoever asked for this work",
            now_ms.saturating_add(LONGEST_WAIT),
        ),
        State::Sleeps(sleep) => match sleep {
            Sleep {
                thing: Some((thing, until_ms)),
                ..
            } => say(thing, *until_ms),
            Sleep { prints: true, .. } | Sleep { silent: true, .. } => Do::Renew,
            Sleep {
                due_ms: Some(due_ms),
                ..
            } => say(
                "a date: its worker looks again then",
                due_ms.saturating_add(WAKES_WITHIN),
            ),
            _ => Do::Nothing,
        },
    }
}

/// The newest call in `history` that leaves something others can see: a commit, a push, a pull
/// request or a note. One that failed doesn't count.
fn shown(history: &[Message]) -> Option<String> {
    static SHOWS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\bgit\s+(?:-\S+\s+(?:[^-\s]\S*\s+)?)*(?:commit|push)\b",
            r"|\bgh\s+ouro-pr\s*(?:$|[\n;|&]|--|edit\b|merge\b|claim\b[^\n]*--(?:says|renew)\b)",
            r"|\bgh\s+(?:issue|pr)\s+(?:comment|create|edit|review)\b",
        ))
        .expect("a valid pattern")
    });
    let failed: HashSet<&str> = history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: true,
                ..
            } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    let calls = history.iter().rev().flat_map(|m| m.content.iter().rev());
    calls
        .filter_map(|b| match b {
            ContentBlock::ToolUse {
                id, name, input, ..
            } if name == "shell" => Some((id, input["command"].as_str()?)),
            _ => None,
        })
        .find(|(id, command)| !failed.contains(id.as_str()) && SHOWS.is_match(command))
        .map(|(id, _)| id.clone())
}

/// Whether `output` has a line after byte `from` unlike every line before it. Numbers don't count,
/// so a loop that prints the time or a counter prints nothing new.
fn prints_news(output: &str, from: usize) -> bool {
    let plain = |line: &str| -> String {
        let mut digits = false;
        line.chars()
            .filter_map(|c| match c.is_ascii_digit() {
                true if digits => None,
                is_digit => {
                    digits = is_digit;
                    Some(if is_digit { '#' } else { c })
                }
            })
            .collect()
    };
    let mut from = from.min(output.len());
    while !output.is_char_boundary(from) {
        from -= 1;
    }
    let (before, after) = output.split_at(from);
    let known: HashSet<String> = before.lines().map(plain).collect();
    let mut new = after.lines().filter(|l| !l.trim().is_empty()).map(plain);
    new.any(|line| !known.contains(&line))
}

/// The last of what is in `path`, and where in the file that begins.
fn output_of(path: &Path) -> (u64, String) {
    let read = || -> std::io::Result<(u64, String)> {
        let mut file = std::fs::File::open(path)?;
        let from = file.metadata()?.len().saturating_sub(MOST_OUTPUT);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(MOST_OUTPUT).read_to_end(&mut bytes)?;
        Ok((from, String::from_utf8_lossy(&bytes).into_owned()))
    };
    read().unwrap_or_default()
}

/// The issue, pull request or run on GitHub that `command` waits for: it names one and does nothing
/// else but look again and again.
fn waits_for(command: &str) -> Option<String> {
    static LOOKS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:sleep\s+[0-9$]|gh\s+ouro-pr\s+watch\b|gh\s+run\s+watch\b)")
            .expect("a valid pattern")
    });
    static THING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/(?:issues|pull|actions/runs)/[0-9]+",
        )
        .expect("a valid pattern")
    });
    static BUILDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:cargo|npm|npx|pnpm|make|xcodebuild|pytest|vitest)\b")
            .expect("a valid pattern")
    });
    if !LOOKS.is_match(command) || BUILDS.is_match(command) {
        return None;
    }
    THING.find(command).map(|thing| thing.as_str().to_string())
}

/// Two links, or a link and the same one with more after it, for the same issue or pull request.
fn same_thing(one: &str, other: &str) -> bool {
    let number = |link: &str| {
        let mut parts = link.trim_start_matches("https://github.com/").split('/');
        let (owner, repo, _, n) = (parts.next(), parts.next(), parts.next(), parts.next());
        Some((owner?.to_lowercase(), repo?.to_lowercase(), n?.to_string()))
    };
    number(one).is_some_and(|one| Some(one) == number(other))
}

fn repo_of(link: &str) -> Option<String> {
    let mut parts = link.strip_prefix("https://github.com/")?.split('/');
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

fn sleep_of(
    arc: &ArcStore,
    own: &[(ScheduledTask, Option<JobMonitor>)],
    issue: &str,
    kept: &mut Kept,
    now_ms: u64,
) -> Sleep {
    let mut sleep = Sleep::default();
    for (task, watch) in own {
        let Some(watch) = watch else {
            let due = task.next_run_ms.filter(|due| *due > now_ms);
            sleep.due_ms = sleep.due_ms.into_iter().chain(due).min();
            continue;
        };
        let Ok(Some(command)) = arc.get_job(&watch.job_id) else {
            continue;
        };
        if command.status != JobStatus::Running {
            continue;
        }
        if let Some(thing) = waits_for(&watch.command).filter(|thing| !same_thing(thing, issue)) {
            sleep.thing = Some((thing, watch.expires_at_ms));
            continue;
        }
        let (begins, output) = output_of(Path::new(&command.log_path));
        let ends = begins + output.len() as u64;
        let read = kept.read.insert(watch.job_id.clone(), ends).unwrap_or(0);
        let from = usize::try_from(read.saturating_sub(begins)).unwrap_or(usize::MAX);
        sleep.prints |= prints_news(&output, from);
        let began_ms = command.start_unix_us.map_or(0, |us| us / 1_000);
        sleep.silent |= now_ms < began_ms.saturating_add(SILENT).min(watch.expires_at_ms);
    }
    sleep
}

/// What `gh ouro-pr status --claim` says of an issue.
#[derive(Debug, PartialEq)]
enum Held {
    By {
        name: String,
        since: String,
        link: String,
        active_ms: u64,
    },
    Nobody,
}

fn held(said: &str) -> Result<Held, String> {
    let line = said
        .lines()
        .skip_while(|l| !l.starts_with("ouro-claim-reader "))
        .nth(1)
        .unwrap_or_default();
    let words: Vec<&str> = line.split_whitespace().collect();
    match &words[..] {
        [
            "claimed" | "lapsed",
            name,
            "since",
            since,
            "comment",
            link,
            "last-activity",
            active,
            ..,
        ] => Ok(Held::By {
            name: (*name).into(),
            since: (*since).into(),
            link: (*link).into(),
            active_ms: parse_iso8601_utc_ms(active).unwrap_or(0),
        }),
        ["free" | "closed", ..] => Ok(Held::Nobody),
        _ => Err(format!("it can't be told who has it: {line}")),
    }
}

/// The notes of each job are in a file named after it in this folder.
fn folder(root: &Path) -> PathBuf {
    root.join("state").join("claims")
}

fn notes_of(root: &Path, id: &str) -> PathBuf {
    folder(root).join(format!("{id}.tsv"))
}

/// One at a time writes the books: the pass, and a turn that has read what it was told.
fn books() -> MutexGuard<'static, ()> {
    static BOOKS: Mutex<()> = Mutex::new(());
    BOOKS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn open_book(root: &Path, id: &str) -> Book {
    let text = std::fs::read_to_string(folder(root).join(format!("{id}.json")));
    text.ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_book(root: &Path, id: &str, change: impl FnOnce(&mut Book)) -> Result<(), String> {
    let _books = books();
    let mut book = open_book(root, id);
    change(&mut book);
    let text = serde_json::to_string(&book).map_err(|e| e.to_string())?;
    let path = folder(root).join(format!("{id}.json"));
    let new = path.with_extension("new");
    std::fs::write(&new, text)
        .and_then(|()| std::fs::rename(&new, &path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// What job `id` has yet to be told about its claims. What `history` shows has been told.
pub(crate) fn news(arc: &ArcStore, id: &str, history: &[Message]) -> Vec<String> {
    // The store is in the `state` folder of the bundle.
    let Some(root) = arc.path().parent().and_then(Path::parent) else {
        return Vec::new();
    };
    if !notes_of(root, id).exists() {
        return Vec::new();
    }
    let tell = open_book(root, id).tell;
    let shows = |text: &String| history.iter().any(|m| m.text().contains(text.as_str()));
    let (told, left): (Vec<String>, Vec<String>) = tell.into_iter().partition(shows);
    if !told.is_empty() {
        // One that can't be saved is only looked for again.
        let _ = save_book(root, id, |book| book.tell.retain(|t| !told.contains(t)));
    }
    left
}

/// Looks at every claim the handed-off jobs of this machine have, and does what is due.
fn pass(arc: &ArcStore, root: &Path, now_ms: u64, gh: Gh<'_>) -> Vec<String> {
    let mut errors = Vec::new();
    let Ok(files) = std::fs::read_dir(folder(root)) else {
        return errors;
    };
    for file in files.flatten() {
        let path = file.path();
        let id = path.file_stem().and_then(|s| s.to_str());
        let (Some(id), true) = (id, path.extension().is_some_and(|e| e == "tsv")) else {
            continue;
        };
        let notes = std::fs::read_to_string(&path).unwrap_or_default();
        let Some((brief, standing)) = hand_off::standing(arc, id) else {
            continue;
        };
        let old = || {
            let age = path.metadata().ok()?.modified().ok()?.elapsed().ok()?;
            Some(age > KEEP)
        };
        if matches!(standing, Standing::Ended) && old() == Some(true) {
            let _ = std::fs::remove_file(path.with_extension("json"));
            let _ = std::fs::remove_file(&path);
            continue;
        }
        for claim in claims(&notes) {
            let mut kept = open_book(root, id)
                .claims
                .remove(&claim.issue)
                .unwrap_or_default();
            if kept.over_ms > 0 && claim.by_job_ms > kept.over_ms {
                // The job has claimed it again.
                kept = Kept::default();
            }
            if now_ms < kept.next_ms || kept.over_ms > 0 {
                continue;
            }
            let was = kept.clone();
            let mut tell = Vec::new();
            let job = Job {
                arc,
                id,
                brief: &brief,
                standing: &standing,
                notes: &path,
                gh,
            };
            if let Err(e) = job.look(&claim, &mut kept, &mut tell, now_ms) {
                errors.push(format!("the claim on {} of job `{id}`: {e}", claim.issue));
                kept.next_ms = now_ms.saturating_add(AGAIN);
            }
            if kept != was || !tell.is_empty() {
                let saved = save_book(root, id, |book| {
                    book.claims.insert(claim.issue.clone(), kept);
                    book.tell.extend(tell);
                });
                errors.extend(saved.err());
            }
        }
    }
    errors
}

struct Job<'a> {
    arc: &'a ArcStore,
    id: &'a str,
    brief: &'a str,
    standing: &'a Standing,
    notes: &'a Path,
    gh: Gh<'a>,
}

impl Job<'_> {
    fn look(
        &self,
        claim: &Claim,
        kept: &mut Kept,
        tell: &mut Vec<String>,
        now_ms: u64,
    ) -> Result<(), String> {
        let own = claim.is_own(self.brief);
        let old = now_ms >= claim.at_ms.saturating_add(DUE);
        let state = match self.standing {
            Standing::Works(moved_ms) => State::Works(*moved_ms),
            Standing::Asks => State::Asks,
            Standing::Ended => State::Ended,
            // Its commands' output is read only when that decides something.
            Standing::Sleeps(_) if !old => return Ok(()),
            Standing::Sleeps(tasks) => {
                State::Sleeps(sleep_of(self.arc, tasks, &claim.issue, kept, now_ms))
            }
        };
        let todo = decide(claim, kept, own, &state, now_ms);
        match &todo {
            Do::Nothing => return Ok(()),
            Do::Leave => {
                kept.over_ms = claim.by_job_ms.max(1);
                return Ok(());
            }
            _ => {}
        }
        let (issue, name) = (claim.issue.as_str(), claim.name.as_str());
        let run = |args: &[&str]| (self.gh)(args, self.notes);
        let now = held(&run(&["status", issue, "--claim"])?)?;
        let Held::By {
            name: holder,
            since,
            link,
            active_ms,
        } = now
        else {
            // Closed, or released by somebody who could.
            kept.over_ms = claim.by_job_ms.max(1);
            return Ok(());
        };
        if holder != name {
            kept.over_ms = claim.by_job_ms.max(1);
            if todo != Do::Release {
                tell.push(lost(issue, &holder, &since));
            }
            return Ok(());
        }
        if !claim.links.contains(&link) {
            // Another session renewed it under this name, so it looks after it from here.
            kept.over_ms = claim.by_job_ms.max(1);
            return Ok(());
        }
        match todo {
            Do::Release => {
                run(&["release", issue, LEFT, "--as", name])?;
                kept.over_ms = claim.by_job_ms.max(1);
            }
            Do::Wait(what, until_ms) => {
                let (mut what, mut until_ms) = (what, until_ms);
                if let Some(repo) =
                    repo_of(&what).filter(|repo| repo_of(issue).as_ref() != Some(repo))
                {
                    // A private repository's name isn't put on an issue others can read.
                    let private = run(&["api", &format!("repos/{repo}"), "--jq", ".private"])?;
                    if private.trim() != "false" {
                        what = "a date: its worker looks again by then".into();
                        until_ms = until_ms.min(now_ms.saturating_add(2 * SILENT));
                    }
                }
                let until = format_iso8601_utc(until_ms);
                let mut wait = format!("Waiting for {what}\nLook again by: {until}");
                if kept.waits_ms > 0 {
                    // A later time counts only with a new word on what was looked at.
                    let now = format_iso8601_utc(now_ms);
                    wait += &format!("\nChecked: at {now} its worker was still waiting for it");
                }
                run(&["claim", issue, "--as", name, "--says", &claim.saying(&wait)])?;
                kept.waits_ms = until_ms;
                kept.next_ms = now_ms.saturating_add(AGAIN);
            }
            _ => {
                let session = format!("scheduled:{}", self.id);
                let newest = shown(&hand_off::saved_history(self.arc, &session));
                if let Some(newest) = newest.filter(|id| *id != kept.shown) {
                    (kept.shown, kept.shown_ms) = (newest, now_ms);
                }
                // A push counts also when a script of the job's made it.
                if active_ms > claim.at_ms.saturating_add(MINUTE) {
                    kept.shown_ms = kept.shown_ms.max(active_ms);
                }
                if claim.unshown(kept) >= MOST_UNSHOWN {
                    if !kept.told {
                        kept.told = true;
                        tell.push(not_renewed(claim));
                    }
                    kept.next_ms = now_ms.saturating_add(AGAIN);
                    return Ok(());
                }
                kept.told = false;
                if kept.waits_ms == 0 && now_ms < active_ms.saturating_add(DUE) {
                    // A push has made it last longer.
                    kept.next_ms = active_ms.saturating_add(DUE);
                    return Ok(());
                }
                run(&["claim", issue, "--as", name, "--renew"])?;
                if kept.waits_ms > 0 {
                    run(&["claim", issue, "--as", name, "--says", &claim.says])?;
                    kept.waits_ms = 0;
                }
                // Until the note of it is read, it isn't renewed again.
                kept.next_ms = now_ms.saturating_add(AGAIN);
            }
        }
        Ok(())
    }
}

impl Claim {
    /// What it says, with `more` under it.
    fn saying(&self, more: &str) -> String {
        match self.says.trim_end() {
            "" => more.into(),
            says => format!("{says}\n\n{more}"),
        }
    }
}

/// What a release says of a job that ended with its claim still standing.
const LEFT: &str = "its worker has ended. If it pushed anything, that is on the branches and pull \
    requests linked on this issue";

fn lost(issue: &str, holder: &str, since: &str) -> String {
    format!(
        "{NEWS_PREFIX} {issue} isn't yours any more: {holder} has it since {since}. Don't take it \
         back and don't push to their branch. If you have unfinished work for it, push it to a \
         branch of your own and say on the issue where it is, then go on with what else you have."
    )
}

fn not_renewed(claim: &Claim) -> String {
    let (issue, name) = (&claim.issue, &claim.name);
    let ends = format_iso8601_utc(claim.at_ms.saturating_add(2 * HOUR));
    format!(
        "{NEWS_PREFIX} your claim on {issue} isn't renewed for you any more, because nothing was \
         committed, pushed or noted for about four hours. It runs out at {ends}, and somebody else \
         can take the issue then. If you are getting somewhere, push what you have or say on the \
         issue where you are, and run `gh ouro-pr claim {issue} --as {name} --renew`. If you're \
         stuck, say there what on and release it."
    )
}

fn real_gh(args: &[&str], notes: &Path) -> Result<String, String> {
    let mut gh = std::process::Command::new("gh");
    gh.env("PATH", ouro_core::exec::tool_path())
        .env(NOTES, notes)
        .env("OURO_CLAIMS_BY", "daemon");
    if args.first() != Some(&"api") {
        gh.arg("ouro-pr");
    }
    gh.args(args);
    super::git::run_with_all_it_starts(
        gh,
        None,
        GH_LIMIT,
        &std::sync::atomic::AtomicBool::new(false),
        &|_| {},
    )
}

#[derive(Default)]
struct Look {
    busy: bool,
    at_ms: u64,
    errors: Vec<String>,
}

fn looks() -> MutexGuard<'static, HashMap<PathBuf, Look>> {
    static LOOKS: LazyLock<Mutex<HashMap<PathBuf, Look>>> = LazyLock::new(Mutex::default);
    LOOKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a [`pass`] on a thread of its own, unless one still runs or has just been. Answers what
/// went wrong in the last one.
pub(crate) fn look(arc: &Arc<ArcStore>, root: &Path, now_ms: u64) -> Vec<String> {
    if !folder(root).is_dir() {
        return Vec::new();
    }
    let errors = {
        let mut looks = looks();
        let look = looks.entry(root.into()).or_default();
        if look.busy || now_ms.saturating_sub(look.at_ms) < EVERY {
            return Vec::new();
        }
        (look.busy, look.at_ms) = (true, now_ms);
        std::mem::take(&mut look.errors)
    };
    let (arc, root) = (Arc::clone(arc), root.to_path_buf());
    std::thread::spawn(move || {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pass(&arc, &root, now_ms, &real_gh)
        }));
        if let Some(look) = looks().get_mut(&root) {
            look.busy = false;
            look.errors = done.unwrap_or_else(|_| vec!["a look at the jobs' claims failed".into()]);
        }
    });
    errors
}

#[cfg(test)]
mod tests;
