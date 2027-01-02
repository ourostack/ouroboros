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
    ArcStore, JobMonitor, JobStatus, ScheduledTask, WakeOn, format_iso8601_utc,
    parse_iso8601_utc_ms,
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
/// A claim's wait is moved on while it still has this long, because nothing said later counts.
/// 55 min: the agent on #6897, 2027-01-02, the same margin as for a renewal
const MOVE_ON: u64 = 55 * MINUTE;
/// How long a job has to have been over before its claim is released: whoever asked for it may have
/// it go on once they have read its result.
/// 10 min: the agent on #6897, 2027-01-02, a guess
const OVER_FOR: u64 = 10 * MINUTE;
/// How many claims are looked up at once.
/// 4: the agent on #6897, 2027-01-02, so that one slow answer doesn't hold up the others; a guess
const AT_ONCE: usize = 4;
/// How often the claims are looked at. Most looks read only local files.
/// 1 min: the agent on #6897, 2027-01-02, a guess
const EVERY: u64 = MINUTE;
/// Longest one call of `gh` may take.
// 4 min: the agent on #6897 2027-01-02, twice the slowest one measured; guess
const GH_LIMIT: Duration = Duration::from_secs(240);
/// How much of a command's output is read to see whether it printed something new.
/// 4 MB: the agent on #6897, 2027-01-02, a guess
const MOST_OUTPUT: u64 = 4_000_000;

/// How long the notes of a job that has ended are kept.
/// 7 days: the agent on #6897, 2027-01-02, for somebody who asks what became of a claim; a guess
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Runs `gh ouro-pr` with these arguments for the job whose notes are in this file.
type Gh<'a> = &'a (dyn Fn(&[&str], &Path) -> Result<String, String> + Sync);
/// The time now, also once a slow look has taken minutes.
type Now<'a> = &'a (dyn Fn() -> u64 + Sync);

/// A claim of the job's that stands by its own notes.
#[derive(Debug, Clone, Default, PartialEq)]
struct Claim {
    issue: String,
    name: String,
    /// When it was last made or renewed.
    at_ms: u64,
    /// When the job itself last did anything with it.
    by_job_ms: u64,
    /// How often the job itself renewed it.
    renewals: usize,
    /// How many notes the job has made about the issue.
    notes: usize,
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
    /// It doesn't count what the claim was last made to say, so that isn't tried again before the
    /// job goes on.
    unheard: bool,
    /// How many notes the job had made when this was done with. Another one begins it again.
    over_at: Option<usize>,
    /// When the job was first seen to be over.
    ended_ms: u64,
    /// The job was told that it isn't renewed any more.
    told: bool,
    /// The last push that made the claim last longer.
    pushed_ms: u64,
    /// What the job had shown before this claim is known.
    known: bool,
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
    /// Ask the job whether the name on it is its own.
    Ask,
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
/// (`claimed`, `held` when it was this name's already, `renewed`, `says`, `released`), the issue's
/// link, the name on the claim, the commit's link, who did it (`job` or `daemon`) and what the claim
/// says, with `\n` for a new line. A last line that is still being written is left for later.
fn claims(notes: &str) -> Vec<Claim> {
    let mut all: Vec<Claim> = Vec::new();
    let mut made: HashMap<String, usize> = HashMap::new();
    let whole = notes.rfind('\n').map_or("", |end| &notes[..end]);
    for line in whole.lines() {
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
        if by_job {
            *made.entry((*issue).into()).or_default() += 1;
        }
        let at = all.iter().position(|c| c.issue == *issue);
        match *did {
            "released" => {
                if let Some(at) = at {
                    all.remove(at);
                }
                continue;
            }
            "claimed" | "held" | "renewed" => {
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
                claim.at_ms = claim.at_ms.max(at_ms);
                claim.renewals += usize::from(by_job && *did == "renewed");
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
            claim.by_job_ms = claim.by_job_ms.max(at_ms);
        }
    }
    for claim in &mut all {
        claim.notes = made.get(&claim.issue).copied().unwrap_or(0);
    }
    all
}

impl Claim {
    /// Whether the name on it is the job's: it is the reference the job's brief gives, or the job
    /// itself renewed it. A job can also claim an issue for the worker it then starts.
    fn is_own(&self, brief: &str) -> bool {
        static REFS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)\brefs?:?\s+[`"']?([a-z0-9][a-z0-9._-]*)"#).expect("a valid pattern")
        });
        let mut refs = REFS.captures_iter(brief).map(|c| c[1].to_string());
        self.renewals > 0 || refs.any(|name| name.trim_end_matches('.') == self.name)
    }

    /// Whether the job has it say that it waits until a time that is still to come.
    fn waits_by_itself(&self, now_ms: u64) -> bool {
        let times = self.says.lines().filter_map(|line| {
            let time = line.trim_start().strip_prefix("Look again by:")?.trim();
            parse_iso8601_utc_ms(&format!("{}:00Z", time.get(..16)?)).ok()
        });
        times.max().is_some_and(|until_ms| until_ms > now_ms)
    }

    /// When it was last made, renewed or kept by a push.
    fn since_ms(&self, kept: &Kept) -> u64 {
        self.at_ms.max(kept.pushed_ms)
    }

    /// Takes in what another job here noted of the same claim: two can be on one piece of work, and
    /// what one renews stands for both.
    fn join(&mut self, other: &Claim) {
        self.at_ms = self.at_ms.max(other.at_ms);
        self.links.extend(other.links.iter().cloned());
        self.renewed.extend(&other.renewed);
        if self.says.is_empty() {
            self.says.clone_from(&other.says);
        }
    }

    /// Renewals since the job last showed something for it.
    fn unshown(&self, kept: &Kept) -> usize {
        let since = self.by_job_ms.max(kept.shown_ms);
        self.renewed.iter().filter(|at| **at > since).count()
    }
}

/// What to do with `claim` now. Who has it is looked up before it is done.
fn decide(claim: &Claim, kept: &Kept, own: bool, state: &State, now_ms: u64) -> Do {
    let since_ms = claim.since_ms(kept);
    let old = now_ms >= since_ms.saturating_add(DUE);
    let waited = kept.waits_ms > 0 || kept.unheard;
    let say = |what: &str, until_ms: u64| {
        let until_ms = until_ms.min(now_ms.saturating_add(LONGEST_WAIT)) / MINUTE * MINUTE;
        let stands = kept.waits_ms > now_ms.saturating_add(MOVE_ON) || until_ms <= kept.waits_ms;
        // A wait that ends before the claim would anyway adds nothing.
        let adds = until_ms > since_ms.saturating_add(2 * HOUR);
        match stands || !adds || kept.unheard || claim.waits_by_itself(now_ms) {
            true => Do::Nothing,
            false => Do::Wait(what.into(), until_ms),
        }
    };
    match state {
        State::Ended if !own => Do::Leave,
        // The work may go on when what it waits for has come.
        State::Ended if claim.waits_by_itself(now_ms) => Do::Nothing,
        State::Ended if now_ms < kept.ended_ms.saturating_add(OVER_FOR) => Do::Nothing,
        State::Ended => Do::Release,
        // A claim that waited ends with its wait, so it is renewed as soon as the job has gone on.
        State::Works(moved_ms) if (old || waited) && *moved_ms > claim.at_ms => match own {
            true => Do::Renew,
            false => Do::Ask,
        },
        State::Works(_) => Do::Nothing,
        _ if !old || !own => Do::Nothing,
        // Asked once. Nobody may ever answer, and then the issue is free again.
        State::Asks if kept.waits_ms > 0 => Do::Nothing,
        State::Asks => say("a person: whoever asked for this work", u64::MAX),
        State::Sleeps(sleep) => match sleep {
            Sleep {
                thing: Some((thing, until_ms)),
                ..
            } => say(thing, until_ms.saturating_add(WAKES_WITHIN)),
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
        // unseen: only asked whether it has a new line, and no model reads it
        file.take(MOST_OUTPUT).read_to_end(&mut bytes)?;
        Ok((from, String::from_utf8_lossy(&bytes).into_owned()))
    };
    read().unwrap_or_default()
}

/// The issue, pull request or run on GitHub that `command` waits for: it names one and does nothing
/// else but look again and again.
fn waits_for(command: &str) -> Option<String> {
    static LOOKS: LazyLock<[Regex; 5]> = LazyLock::new(|| {
        [
            r"\b(?:sleep\s+[0-9$]|gh\s+ouro-pr\s+watch\b|gh\s+run\s+watch\b)",
            r"\b(?:cargo|npm|npx|pnpm|make|xcodebuild|pytest|vitest)\b",
            r"https://github\.com/([\w.-]+/[\w.-]+)/(issues|pull|actions/runs)/([0-9]+)",
            r"\brepos/([\w.-]+/[\w.-]+)/(issues|pulls|actions/runs)/([0-9]+)",
            r"\bgh\s+(issue|pr|run)\s+(?:view|watch|checks)\s+([0-9]+)\b[^\n;|&]*\s(?:-R|--repo)[\s=]+([\w.-]+/[\w.-]+)",
        ]
        .map(|p| Regex::new(p).expect("a valid pattern"))
    });
    let [looks, builds, link, path, view] = &*LOOKS;
    if !looks.is_match(command) || builds.is_match(command) {
        return None;
    }
    let (repo, kind, number) =
        if let Some(c) = link.captures(command).or_else(|| path.captures(command)) {
            (c[1].to_string(), c[2].to_string(), c[3].to_string())
        } else {
            let c = view.captures(command)?;
            (c[3].to_string(), c[1].to_string(), c[2].to_string())
        };
    let kind = match kind.as_str() {
        "issue" | "issues" => "issues",
        "pr" | "pull" | "pulls" => "pull",
        _ => "actions/runs",
    };
    Some(format!("https://github.com/{repo}/{kind}/{number}"))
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
        if watch.wake_on == WakeOn::Event {
            // It has no command. What it listens for may be private, so only its end is said.
            let ends = Some(watch.expires_at_ms);
            sleep.due_ms = sleep.due_ms.into_iter().chain(ends).min();
            continue;
        }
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
    Closed,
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
        ["free", ..] => Ok(Held::Nobody),
        ["closed", ..] => Ok(Held::Closed),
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

fn notes_in(path: &Path) -> Vec<Claim> {
    let bytes = std::fs::read(path).unwrap_or_default();
    claims(&String::from_utf8_lossy(&bytes))
}

/// Looks at every claim the handed-off jobs of this machine have, and does what is due.
fn pass(arc: &ArcStore, root: &Path, now: Now<'_>, gh: Gh<'_>) -> Vec<String> {
    let Ok(files) = std::fs::read_dir(folder(root)) else {
        return Vec::new();
    };
    let mut todo: Vec<(String, PathBuf, Claim)> = Vec::new();
    for path in files.flatten().map(|f| f.path()) {
        let id = path.file_stem().and_then(|s| s.to_str());
        let (Some(id), true) = (id, path.extension().is_some_and(|e| e == "tsv")) else {
            continue;
        };
        let age = || path.metadata().ok()?.modified().ok()?.elapsed().ok();
        let ended = |(_, standing): (_, Standing)| matches!(standing, Standing::Ended);
        if age().is_some_and(|age| age > KEEP)
            && hand_off::standing(arc, id, now()).is_none_or(ended)
        {
            let _ = std::fs::remove_file(path.with_extension("json"));
            let _ = std::fs::remove_file(&path);
            continue;
        }
        todo.extend(
            notes_in(&path)
                .into_iter()
                .map(|c| (id.to_string(), path.clone(), c)),
        );
    }
    // The one that runs out first goes first.
    todo.sort_by_key(|(.., claim)| std::cmp::Reverse(claim.at_ms));
    let (todo, errors) = (Mutex::new(todo), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        let work = || {
            loop {
                let next = todo.lock().unwrap_or_else(PoisonError::into_inner).pop();
                let Some((id, notes, claim)) = next else {
                    return;
                };
                if let Err(e) = look_at(arc, root, &id, &notes, &claim, now, gh) {
                    let e = format!("the claim on {} of job `{id}`: {e}", claim.issue);
                    errors
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(e);
                }
            }
        };
        for _ in 1..AT_ONCE {
            // Without another thread the one here does them all.
            let _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    errors.into_inner().unwrap_or_else(PoisonError::into_inner)
}

fn look_at(
    arc: &ArcStore,
    root: &Path,
    id: &str,
    notes: &Path,
    claim: &Claim,
    now: Now<'_>,
    gh: Gh<'_>,
) -> Result<(), String> {
    let now_ms = now();
    // The ones looked up before it may have taken minutes.
    let Some(mut claim) = notes_in(notes).into_iter().find(|c| c.issue == claim.issue) else {
        return Ok(());
    };
    let was = open_book(root, id)
        .claims
        .remove(&claim.issue)
        .unwrap_or_default();
    let mut kept = match was.over_at {
        Some(at) if at == claim.notes => return Ok(()),
        // The job has claimed it again.
        Some(_) => Kept::default(),
        None => was.clone(),
    };
    if now_ms < kept.next_ms {
        return Ok(());
    }
    let Some((brief, standing)) = hand_off::standing(arc, id, now()) else {
        return Ok(());
    };
    let (mut tell, job) = (
        Vec::new(),
        Job {
            arc,
            id,
            brief: &brief,
            notes,
            now,
            gh,
        },
    );
    for (_, other) in job.others_with(&claim) {
        claim.join(&other);
    }
    let looked = job.look(&claim, &mut kept, &standing, &mut tell);
    if looked.is_err() {
        // What a command printed counts again at the next try.
        kept.read = was.read.clone();
        kept.next_ms = now().saturating_add(AGAIN);
    }
    if kept != was || !tell.is_empty() {
        save_book(root, id, |book| {
            book.claims.insert(claim.issue.clone(), kept);
            book.tell.extend(tell);
        })?;
    }
    looked
}

struct Job<'a> {
    arc: &'a ArcStore,
    id: &'a str,
    brief: &'a str,
    notes: &'a Path,
    now: Now<'a>,
    gh: Gh<'a>,
}

impl Job<'_> {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        (self.gh)(args, self.notes)
    }

    fn held(&self, issue: &str) -> Result<Held, String> {
        held(&self.run(&["status", issue, "--claim"])?)
    }

    /// The newest thing the job's history shows that others can see.
    fn shown(&self) -> String {
        let session = format!("scheduled:{}", self.id);
        shown(&hand_off::saved_history(self.arc, &session)).unwrap_or_default()
    }

    /// The same claim in the notes of other jobs here, each with the job's id.
    fn others_with(&self, claim: &Claim) -> Vec<(String, Claim)> {
        let files = self.notes.parent().map(std::fs::read_dir);
        let Some(Ok(files)) = files else {
            return Vec::new();
        };
        let paths = files.flatten().map(|f| f.path());
        let others =
            paths.filter(|path| path != self.notes && path.extension().is_some_and(|e| e == "tsv"));
        let same = |c: &Claim| c.issue == claim.issue && c.name == claim.name;
        others
            .filter_map(|path| {
                let id = path.file_stem()?.to_str()?.to_string();
                Some((id, notes_in(&path).into_iter().find(same)?))
            })
            .collect()
    }

    /// Whether another job that hasn't ended has this claim too, as the next one on the same work.
    fn is_shared(&self, claim: &Claim) -> bool {
        self.others_with(claim).iter().any(|(id, _)| {
            hand_off::standing(self.arc, id, (self.now)())
                .is_some_and(|(_, standing)| !matches!(standing, Standing::Ended))
        })
    }

    /// The claim as the job's notes have it now, if the job has noted anything since `claim` was
    /// read.
    fn changed(&self, claim: &Claim) -> Option<Option<Claim>> {
        let now = notes_in(self.notes);
        let now = now.into_iter().find(|c| c.issue == claim.issue);
        (now.as_ref().map(|c| c.notes) != Some(claim.notes)).then_some(now)
    }

    /// Has the claim say `text`. What the job has it say meanwhile is put back.
    fn say(&self, claim: &Claim, text: &str) -> Result<(), String> {
        let says = |text: &str| {
            self.run(&["claim", &claim.issue, "--as", &claim.name, "--says", text])
                .map(|_| ())
        };
        says(text)?;
        match self.changed(claim) {
            Some(Some(now)) if now.name == claim.name && now.says != claim.says => says(&now.says),
            _ => Ok(()),
        }
    }

    fn look(
        &self,
        claim: &Claim,
        kept: &mut Kept,
        standing: &Standing,
        tell: &mut Vec<String>,
    ) -> Result<(), String> {
        let now_ms = (self.now)();
        let over = Some(claim.notes);
        if !kept.known {
            (kept.known, kept.shown) = (true, self.shown());
        }
        let old = now_ms >= claim.since_ms(kept).saturating_add(DUE);
        match standing {
            Standing::Ended if kept.ended_ms == 0 => kept.ended_ms = now_ms,
            Standing::Ended => {}
            _ => kept.ended_ms = 0,
        }
        let state = match standing {
            Standing::Works(moved_ms) => State::Works(*moved_ms),
            Standing::Asks => State::Asks,
            Standing::Ended => State::Ended,
            // Its commands' output is read only when that decides something.
            Standing::Sleeps(_) if !old => return Ok(()),
            Standing::Sleeps(tasks) => {
                State::Sleeps(sleep_of(self.arc, tasks, &claim.issue, kept, now_ms))
            }
        };
        let own = claim.is_own(self.brief);
        let todo = decide(claim, kept, own, &state, now_ms);
        match &todo {
            Do::Nothing => return Ok(()),
            Do::Leave => {
                kept.over_at = over;
                return Ok(());
            }
            Do::Release if self.is_shared(claim) => {
                kept.over_at = over;
                return Ok(());
            }
            _ => {}
        }
        let (issue, name) = (claim.issue.as_str(), claim.name.as_str());
        let works = own && todo != Do::Release;
        let (holder, since, link, active_ms) = match self.held(issue)? {
            Held::By {
                name,
                since,
                link,
                active_ms,
            } => (name, since, link, active_ms),
            nobody => {
                kept.over_at = over;
                if works && nobody == Held::Nobody && self.changed(claim).is_none() {
                    tell.push(freed(claim, now_ms));
                }
                return Ok(());
            }
        };
        if holder != name {
            kept.over_at = over;
            if works {
                tell.push(lost(issue, &holder, &since));
            }
            return Ok(());
        }
        let known = |link: &String| {
            claim.links.contains(link)
                // Another job here may have renewed it a moment ago.
                || (self.others_with(claim).iter()).any(|(_, other)| other.links.contains(link))
        };
        if !known(&link) {
            // Another session renewed it under this name, so it looks after it from here.
            kept.over_at = over;
            return Ok(());
        }
        if self.changed(claim).is_some() {
            // The job has just done something with it itself, so it is looked at afresh.
            return Ok(());
        }
        if todo == Do::Release {
            // The job, or another one on the same work, may have gone on while that was looked up.
            let now = hand_off::standing(self.arc, self.id, (self.now)());
            let over_now = now.is_some_and(|(_, standing)| matches!(standing, Standing::Ended));
            if over_now && !self.is_shared(claim) {
                self.run(&["release", issue, LEFT, "--as", name])?;
                kept.over_at = over;
                tell.push(let_go(claim, now_ms));
            }
            return Ok(());
        }
        self.see_what_it_shows(claim, kept, active_ms);
        let waited = kept.waits_ms > 0 || kept.unheard;
        if !waited && now_ms < kept.pushed_ms.saturating_add(DUE) {
            // A push has made it last longer.
            return Ok(());
        }
        if todo == Do::Ask {
            kept.over_at = over;
            tell.push(whose(claim));
            return Ok(());
        }
        // A wait for one thing that is open ends with that thing, so it can't last for ever.
        let for_a_thing = matches!(&todo, Do::Wait(what, _) if repo_of(what).is_some());
        if claim.unshown(kept) >= MOST_UNSHOWN && !for_a_thing {
            if !kept.told {
                kept.told = true;
                tell.push(not_renewed(claim, kept));
            }
            kept.next_ms = now_ms.saturating_add(AGAIN);
            return Ok(());
        }
        match todo {
            Do::Wait(what, until_ms) => self.wait(claim, kept, what, until_ms),
            _ => self.renew(claim, kept),
        }
    }

    /// Takes in what the job has shown since the last look.
    fn see_what_it_shows(&self, claim: &Claim, kept: &mut Kept, active_ms: u64) {
        let now_ms = (self.now)();
        let newest = self.shown();
        if !newest.is_empty() && newest != kept.shown {
            (kept.shown, kept.shown_ms) = (newest, now_ms);
        }
        // A push counts also when a script of the job's made it. For a claim that waits the time is
        // the one it waits until, which shows nothing.
        let waits = kept.waits_ms > 0 || kept.unheard || claim.says.contains("Look again by:");
        if !waits && active_ms <= now_ms && active_ms > claim.at_ms.saturating_add(MINUTE) {
            kept.pushed_ms = kept.pushed_ms.max(active_ms);
            kept.shown_ms = kept.shown_ms.max(active_ms);
        }
        if claim.unshown(kept) < MOST_UNSHOWN {
            kept.told = false;
        }
    }

    /// Has the claim say what the job waits for, and until when.
    fn wait(
        &self,
        claim: &Claim,
        kept: &mut Kept,
        mut what: String,
        mut until_ms: u64,
    ) -> Result<(), String> {
        let (issue, now_ms) = (claim.issue.as_str(), (self.now)());
        if let Some(repo) = repo_of(&what).filter(|repo| repo_of(issue).as_ref() != Some(repo)) {
            // A private repository's name isn't put on an issue others can read.
            let private = self.run(&["api", &format!("repos/{repo}"), "--jq", ".private"])?;
            if private.trim() != "false" {
                what = "a date: its worker looks again by then".into();
                until_ms = until_ms.min(now_ms.saturating_add(2 * SILENT)) / MINUTE * MINUTE;
            }
        }
        // A later time than an earlier wait's counts only with a new word on what was looked at.
        let wait = format!(
            "Waiting for {what}\nLook again by: {}\nChecked: at {} its worker was waiting for it",
            to_the_minute(until_ms),
            to_the_minute(now_ms)
        );
        // Kept first, so that the words are taken out again whatever becomes of the next calls.
        (kept.waits_ms, kept.next_ms) = (until_ms, now_ms.saturating_add(AGAIN));
        self.say(claim, &claim.saying(&wait))?;
        if self.changed(claim).is_some() {
            return Ok(());
        }
        // The rules for what counts as a wait are the tool's, so it is asked whether this one does.
        match self.held(issue)? {
            Held::By { active_ms, .. } if active_ms.abs_diff(until_ms) < MINUTE => Ok(()),
            _ => {
                (kept.waits_ms, kept.unheard) = (0, true);
                Err("the claim doesn't count what it was made to say it waits for".into())
            }
        }
    }

    fn renew(&self, claim: &Claim, kept: &mut Kept) -> Result<(), String> {
        let (issue, name) = (claim.issue.as_str(), claim.name.as_str());
        self.run(&["claim", issue, "--as", name, "--renew"])?;
        // Until the note of it is read, it isn't renewed again.
        kept.next_ms = (self.now)().saturating_add(AGAIN);
        if kept.waits_ms > 0 || kept.unheard {
            if self.changed(claim).is_none() {
                self.say(claim, &claim.says)?;
            }
            (kept.waits_ms, kept.unheard) = (0, false);
        }
        Ok(())
    }
}

/// A time as the claim's own lines have it: `gh ouro-pr` reads no seconds there.
fn to_the_minute(ms: u64) -> String {
    let whole = format_iso8601_utc(ms);
    format!("{}Z", whole.get(..16).unwrap_or(&whole))
}

impl Claim {
    /// What it says, with `more` under it.
    fn saying(&self, more: &str) -> String {
        // An earlier wait of the job's would be read in place of this one.
        let waits = [
            "Waiting for",
            "Waiting on",
            "Blocked",
            "Look again by:",
            "Checked:",
        ];
        let notes = self
            .says
            .lines()
            .filter(|l| !waits.iter().any(|w| l.starts_with(w)));
        match notes.collect::<Vec<_>>().join("\n").trim_end() {
            "" => more.into(),
            says => format!("{says}\n\n{more}"),
        }
    }
}

/// What a release says of a job that ended with its claim still standing.
const LEFT: &str = "its worker has ended. If it pushed anything, that is on the branches and pull \
    requests linked on this issue";

/// Each has its time, because what the job's history shows already isn't told again.
fn let_go(claim: &Claim, now_ms: u64) -> String {
    let (issue, name, at) = (&claim.issue, &claim.name, to_the_minute(now_ms));
    format!(
        "{NEWS_PREFIX} your claim on {issue} was released at {at}, when you had finished. If you go on with \
         it, run `gh ouro-pr claim {issue} --as {name}` first, and stop if somebody else has it."
    )
}

fn freed(claim: &Claim, now_ms: u64) -> String {
    let (issue, name, at) = (&claim.issue, &claim.name, to_the_minute(now_ms));
    format!(
        "{NEWS_PREFIX} nobody has {issue} any more, seen at {at}: your claim was released. If you \
         still work on it, run `gh ouro-pr claim {issue} --as {name}` before you go on, and stop if \
         somebody else has it."
    )
}

fn whose(claim: &Claim) -> String {
    let (issue, name) = (&claim.issue, &claim.name);
    format!(
        "{NEWS_PREFIX} your claim on {issue} is in the name {name}, and this job's brief doesn't say \
         that is you, so it runs out two hours after it was made. If you build it yourself, run \
         `gh ouro-pr claim {issue} --as {name} --renew` once: from then on it is kept for you while \
         you work. If it is another worker's, leave it to them."
    )
}

fn lost(issue: &str, holder: &str, since: &str) -> String {
    format!(
        "{NEWS_PREFIX} {issue} isn't yours any more: {holder} has it since {since}. Don't take it \
         back and don't push to their branch. If you have unfinished work for it, push it to a \
         branch of your own and say on the issue where it is, then go on with what else you have."
    )
}

fn not_renewed(claim: &Claim, kept: &Kept) -> String {
    let (issue, name) = (&claim.issue, &claim.name);
    let ends =
        format_iso8601_utc((claim.since_ms(kept).saturating_add(2 * HOUR)).max(kept.waits_ms));
    format!(
        "{NEWS_PREFIX} your claim on {issue} isn't renewed for you any more, because no commit, \
         push or note for it has been seen since you claimed it or last showed one. It runs out at {ends}, and somebody else \
         can take the issue then. If you are getting somewhere, push what you have or say on the \
         issue where you are, and run `gh ouro-pr claim {issue} --as {name} --renew`. If you're \
         stuck, say there what is in the way and release it."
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
    let mut errors = {
        let mut looks = looks();
        let look = looks.entry(root.into()).or_default();
        if look.busy || now_ms.saturating_sub(look.at_ms) < EVERY {
            return Vec::new();
        }
        (look.busy, look.at_ms) = (true, now_ms);
        std::mem::take(&mut look.errors)
    };
    let (arc, of) = (Arc::clone(arc), root.to_path_buf());
    let began = std::time::Instant::now();
    let now = move || {
        let since = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        now_ms.saturating_add(since)
    };
    let started = std::thread::Builder::new().spawn(move || {
        let root = of;
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pass(&arc, &root, &now, &real_gh)
        }));
        if let Some(look) = looks().get_mut(&root) {
            look.busy = false;
            look.errors = done.unwrap_or_else(|_| vec!["a look at the jobs' claims failed".into()]);
        }
    });
    if let Err(e) = started {
        // A Mac that is out of threads is tried again with the next look.
        if let Some(look) = looks().get_mut(root) {
            look.busy = false;
        }
        errors.push(format!("the jobs' claims couldn't be looked at: {e}"));
    }
    errors
}

#[cfg(test)]
mod tests;
