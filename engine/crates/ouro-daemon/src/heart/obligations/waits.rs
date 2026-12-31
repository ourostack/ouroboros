//! What a part of an ask waits for, and whether that has happened.
//!
//! Its card row says so in its Evidence, in a form this can check: `waits for owner/repo#12`,
//! `waits for owner/repo#12 to be released in v2-*` or `waits for 2027-01-04`. A wait in any other
//! words is the agent's to judge, and nothing here guesses at it.
//!
//! The hourly sweep asks GitHub and keeps the answers in `state/waits.json`, so that no turn has to.
//! It then saves how each part's wait stands on the part itself ([`record`]), for programs that read
//! the asks from outside a turn.

use super::rows::Cards;
use super::unfinished_ask;
use crate::heart::notes::{ended, passing, pattern};
use ouro_arc::{ArcError, ArcStore, KIND_OBLIGATIONS, parse_iso8601_utc_ms};
use ouro_mind::now::{CardRow, RowState, RowWait, Step, ago};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

const FILE: &str = "state/waits.json";
/// The parts [`record`] last looked at, and when.
const LOOKED: &str = "state/waits-looked.json";
/// A wait first seen longer than this after the look before it may have begun at any time in
/// between, so its start isn't known. 2 h: this lane's agent 12-30, for an hourly sweep that runs
/// late or waits for GitHub; a guess
const KNOWN_WITHIN_MS: u64 = 2 * 60 * 60 * 1000;

/// One wait: a reference, a commit's release or a day. Its repository has to be named in full.
const WAIT: &str = r"(?:(?:https://github\.com/[\w-]+/[\w.-]+/(?:pull|issues)/\d+|[\w-]+/[\w.-]+(?:#\d+|@[0-9a-f]{7,40}))(?: to (?:close|merge|land|be (?:closed|merged)|be released(?: in [\w./-]*[\w*])?))?|\d{4}-\d\d-\d\d)";
const FOR: &str = r"(?:wait(?:s|ing)? (?:for|on|until|till)|await(?:s|ing)?)";
/// Anything that says it waits, whether or not this can check it.
static SAYS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?i)\b(?:{FOR}|waits|waiting|blocked|on hold|pending|not before)\b"
    ))
});
/// What says that something else is waited for too, in the words around a wait: `Needs Sam's ok.`
static NEEDS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)\b(?:needs?|requires?|depends?|has to|have to|must|first|until|till)\b")
});
/// What may turn a denied wait into a live one: `no longer waits for a/b#1 but for a/b#2`.
static TURNS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(?:and|but|now|still|yet|instead|only)\b"));
/// What comes right before it when nothing is waiting.
static NOT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:\b(?:no longer|was|were|had been|had to|no need to)|(?:\b(?:no longer|not|never)|n['’]t) (?:has|have|needs?) to|(?:\b(?:not|never)|n['’]t)(?: yet)?(?: been)?) $",
    )
});
/// All that may come before it in its sentence for it to be waiting now. After anything else, as in
/// `nobody has to wait for` or `merged without waiting for`, only the agent can tell.
static NOW: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:^|[.;] |\()(?:(?:and|then|it|this|still|now|also|is|has been|must|has to|needs to) )*$",
    )
});
/// The waits, and whatever is said after them.
static WAITS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?i)^{FOR} (?P<all>{WAIT}(?:(?:, and |, | and ){WAIT})*)(?P<after>.*)$"
    ))
});
/// All that may come after them: nothing, or a few words on whom to tell. Anything else may be more
/// of the wait, as in `to merge, then release` or `to merge. Needs Sam's ok`.
static LAST: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(?:\.?\)?\.?|[;,]? (?:and )?(?:then )?(?:tell|ask)(?P<whom>(?: [\p{L}'’-]+){1,3})\.?)$",
    )
});
static MORE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)\b(?:once|when|after|until|till|if|unless|and|or|but|needs?|waits?)\b")
});
static EACH: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("(?i){WAIT}")));
static PARTS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(?:https://github\.com/)?(?P<repo>[\w-]+/[\w.-]+?)(?:(?:#|/pull/|/issues/)(?P<n>\d+)|@(?P<sha>[0-9a-f]+))(?: to (?:be )?(?P<what>\w+)(?: in (?P<tag>\S+))?)?$",
    )
});
static DAY: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\d{4}-\d\d-\d\d$"));
/// What a release's tag starts with, before its version.
static LINE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:(.*?)\d+\.\d|(.*?)\d+$)"));

type Get<'a> = &'a dyn Fn(&str) -> Result<String, String>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Wait {
    /// `owner/repo#12` closes, merged or not.
    Closes(String),
    Merges(String),
    /// A release holds the pull request `owner/repo#12` or the commit `owner/repo@sha`, under a tag
    /// that starts as this one does before its `*`.
    Released(String, Option<String>),
    /// This day has begun.
    Day(String),
}

impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closes(of) => write!(f, "{of} to close"),
            Self::Merges(of) => write!(f, "{of} to merge"),
            Self::Released(of, None) => write!(f, "{of} to be released"),
            Self::Released(of, Some(tag)) => write!(f, "{of} to be released in {tag}"),
            Self::Day(day) => f.write_str(day),
        }
    }
}

impl Wait {
    fn parse(text: &str) -> Option<Self> {
        let Some(c) = PARTS.captures(text) else {
            return Some(Self::Day(text.to_string()));
        };
        let of = match (c.name("n"), c.name("sha")) {
            (Some(n), _) => format!("{}#{}", &c["repo"], n.as_str()),
            (_, Some(sha)) => format!("{}@{}", &c["repo"], sha.as_str()),
            _ => return None,
        };
        let what = c.name("what").map(|w| w.as_str().to_ascii_lowercase());
        match what.as_deref() {
            Some("released") => {
                let tag = c.name("tag").map(|t| t.as_str().to_string());
                Some(Self::Released(of, tag))
            }
            // A commit doesn't close or merge.
            _ if c.name("n").is_none() => None,
            None | Some("close" | "closed") => Some(Self::Closes(of)),
            _ => Some(Self::Merges(of)),
        }
    }
}

/// What a row says it waits for.
#[derive(Debug, PartialEq, Eq)]
enum Says {
    Nothing,
    /// Some of it is only in words.
    Words,
    These(BTreeSet<Wait>),
}

fn waits(evidence: &str) -> Says {
    let evidence = evidence.replace('`', "");
    let evidence = evidence.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut these = BTreeSet::new();
    for at in SAYS.find_iter(&evidence).map(|m| m.start()) {
        let (before, from) = evidence.split_at(at);
        if NOT.is_match(before) {
            // A later wait speaks for itself.
            let mut own = from;
            if SAYS.find_iter(from).nth(1).is_some() {
                own = own.split("; ").next().unwrap_or(own);
                own = own.split(". ").next().unwrap_or(own);
            }
            if TURNS.is_match(own) {
                return Says::Words;
            }
            continue;
        }
        let (Some(clause), Some(now)) = (WAITS.captures(from), NOW.find(before)) else {
            return Says::Words;
        };
        if NEEDS.is_match(&before[..now.start()]) {
            return Says::Words;
        }
        let last = LAST.captures(&clause["after"]);
        if !last.is_some_and(|c| c.name("whom").is_none_or(|w| !MORE.is_match(w.as_str()))) {
            return Says::Words;
        }
        // `a/b#1 and a/b#2 to merge` waits for both to merge.
        let mut ending = "";
        let each: Vec<&str> = EACH.find_iter(&clause["all"]).map(|m| m.as_str()).collect();
        for wait in each.into_iter().rev() {
            let whole = match wait.find(' ') {
                Some(at) => {
                    ending = &wait[at..];
                    wait.to_string()
                }
                None if DAY.is_match(wait) => wait.to_string(),
                None => format!("{wait}{ending}"),
            };
            let Some(wait) = Wait::parse(&whole) else {
                return Says::Words;
            };
            these.insert(wait);
        }
    }
    if these.is_empty() {
        Says::Nothing
    } else {
        Says::These(these)
    }
}

/// The waits of a row that is still to be finished.
fn waits_of(row: &CardRow) -> Says {
    match (&row.state, &row.evidence) {
        (RowState::Recorded(state), Some(evidence))
            if !matches!(state.as_str(), "delivered" | "dropped") =>
        {
            waits(evidence)
        }
        _ => Says::Nothing,
    }
}

/// The key each wait that GitHub has to be asked about is kept under.
fn to_ask(row: &CardRow) -> Vec<String> {
    let Says::These(waits) = waits_of(row) else {
        return Vec::new();
    };
    let asked = waits.iter().filter(|wait| !matches!(wait, Wait::Day(_)));
    asked.map(Wait::to_string).collect()
}

/// What happened, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Happened {
    what: String,
    at_ms: u64,
    /// It can't be undone, so there is no need to ask again.
    #[serde(default)]
    stays: bool,
}

/// The last answer about each wait: `Ok(None)` while it goes on, or why it can't be told.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answers(BTreeMap<String, Result<Option<Happened>, String>>);

/// How each thing a row waits for stands.
#[derive(Debug, Default)]
struct Stands {
    /// Hasn't happened, and whether that was checked.
    left: Vec<(String, bool)>,
    /// What happened, and when.
    over: Vec<(String, u64)>,
    /// Can't be told, and why.
    unknown: Vec<String>,
}

fn write(bundle_root: &Path, file: &str, body: &impl Serialize) -> std::io::Result<()> {
    let file = bundle_root.join(file);
    let mut new = tempfile::NamedTempFile::new_in(file.parent().unwrap_or(bundle_root))?;
    std::io::Write::write_all(&mut new, &serde_json::to_vec(body)?)?;
    new.persist(file)?;
    Ok(())
}

impl Answers {
    pub(crate) fn read(bundle_root: &Path) -> Self {
        let text = std::fs::read_to_string(bundle_root.join(FILE)).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    fn stands(&self, waits: &BTreeSet<Wait>, now_ms: u64) -> Stands {
        let mut stands = Stands::default();
        for wait in waits {
            let key = wait.to_string();
            let answer = match wait {
                Wait::Day(day) => Some(begins(day).map(|at_ms| {
                    (now_ms >= at_ms).then(|| Happened {
                        what: format!("{day} has begun"),
                        at_ms,
                        stays: true,
                    })
                })),
                _ => self.0.get(&key).cloned(),
            };
            match answer {
                Some(Ok(Some(h))) => stands.over.push((h.what, h.at_ms)),
                Some(Ok(None)) => stands.left.push((key, true)),
                Some(Err(why)) => {
                    let why = format!("{key}, which can't be checked: {why}");
                    stands.unknown.push(why);
                }
                None => stands.left.push((key, false)),
            }
        }
        stands
    }

    /// How `row`'s wait stands at `now_ms`, if it says one that can be checked. It is over once
    /// everything it waits for has happened.
    pub(crate) fn of(&self, row: &CardRow, now_ms: u64) -> Option<RowWait> {
        let waits = match waits_of(row) {
            Says::Nothing => return None,
            Says::Words => return Some(RowWait::Words),
            Says::These(waits) => waits,
        };
        let Stands {
            left,
            over,
            unknown,
        } = self.stands(&waits, now_ms);
        Some(if !unknown.is_empty() {
            RowWait::Unknown(unknown.join(", "))
        } else if !left.is_empty() {
            let left = left.into_iter().map(|(key, checked)| match checked {
                true => key,
                false => format!("{key} (not checked yet)"),
            });
            RowWait::For(left.collect::<Vec<_>>().join(", "))
        } else {
            // A day has no hour worth telling.
            let over = over.into_iter().map(|(what, at_ms)| {
                if what.ends_with(" has begun") {
                    return what;
                }
                format!("{what} {} ago", ago(now_ms.saturating_sub(at_ms)))
            });
            RowWait::Over(over.collect::<Vec<_>>().join(", "))
        })
    }

    /// The same for programs outside a turn: its state, the reason in words that stay the same
    /// while it does, and when that began, where what happened tells.
    fn to_record(&self, row: &CardRow, now_ms: u64) -> Option<(&'static str, String, Option<u64>)> {
        let waits = match waits_of(row) {
            Says::Nothing => return None,
            // Only the agent can tell, so this passes on what it wrote.
            Says::Words => return Some(("unknown", row.evidence.clone()?, None)),
            Says::These(waits) => waits,
        };
        let Stands {
            left,
            over,
            unknown,
        } = self.stands(&waits, now_ms);
        let unchecked: Vec<_> = (left.iter())
            .filter(|(_, checked)| !checked)
            .map(|(key, _)| format!("{key}, which hasn't been checked yet"))
            .collect();
        Some(if !unknown.is_empty() {
            ("unknown", unknown.join(", "), None)
        } else if !unchecked.is_empty() {
            ("unknown", unchecked.join(", "), None)
        } else if !left.is_empty() {
            let left: Vec<_> = left.into_iter().map(|(key, _)| key).collect();
            ("waiting", left.join(", "), None)
        } else {
            let last = over.iter().map(|(_, at_ms)| *at_ms).max();
            let over: Vec<_> = over.into_iter().map(|(what, _)| what).collect();
            ("ready", over.join(", "), last)
        })
    }
}

/// The parts the last look could tell about, each as its ask, number and row, and when it was.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Looked {
    at_ms: u64,
    parts: BTreeSet<String>,
}

/// Whether what `was` recorded goes on in `state` and `reason`. Fewer things left to wait for is
/// the same wait; anything else is a new one.
fn goes_on(was: &Value, state: &str, reason: &str) -> bool {
    let Some(before) = was["reason"].as_str().filter(|_| was["state"] == state) else {
        return false;
    };
    let before: Vec<_> = before.split(", ").collect();
    before.join(", ") == reason
        || (state == "waiting" && reason.split(", ").all(|left| before.contains(&left)))
}

/// Saves on each part left of an open ask how its wait stands: `wait: {state, reason, since}`, with
/// `state` one of `waiting`, `ready` (what it waited for has happened, which doesn't mean the part
/// is done) or `unknown`. `since` is when that began, or when a sweep first saw it if that was within
/// [`KNOWN_WITHIN_MS`], else null. A part that says no wait has none, nor does one that is done.
/// Says whether anything changed.
pub(crate) fn record(arc: &ArcStore, bundle_root: &Path, now_ms: u64) -> ouro_arc::Result<bool> {
    let answers = Answers::read(bundle_root);
    let last = std::fs::read_to_string(bundle_root.join(LOOKED)).unwrap_or_default();
    let last: Looked = serde_json::from_str(&last).unwrap_or_default();
    let recent = now_ms.saturating_sub(last.at_ms) <= KNOWN_WITHIN_MS;
    let mut looked = Looked {
        at_ms: now_ms,
        parts: BTreeSet::new(),
    };
    let mut cards = Cards::default();
    let mut changed = false;
    for mut ask in arc.list(KIND_OBLIGATIONS)? {
        loop {
            let made = ask.body["createdAt"].as_str();
            let made = made.and_then(|at| parse_iso8601_utc_ms(at).ok());
            let new = made.is_some_and(|at| at >= last.at_ms);
            let left = match unfinished_ask(&ask.body) {
                true => cards.steps(bundle_root, &ask.body),
                false => Vec::new(),
            };
            let mut body = ask.body.clone();
            let mut seen = Vec::new();
            for (i, step) in (body["steps"].as_array_mut().into_iter().flatten()).enumerate() {
                let Some(step) = step.as_object_mut() else {
                    continue;
                };
                let was = step.remove("wait").unwrap_or_default();
                let part = left.iter().find(|part| part.number == i + 1);
                let Some(Step { row: Some(row), .. }) = part else {
                    continue;
                };
                let part = format!("{}#{} {}", ask.id, i + 1, row.id);
                let before = last.parts.contains(&part);
                // A card that can't be read may come back with a wait it had all along.
                if cards.could_read(row) {
                    seen.push(part);
                }
                let Some((state, reason, at_ms)) = answers.to_record(row, now_ms) else {
                    continue;
                };
                let since = match at_ms {
                    Some(at_ms) => json!(at_ms),
                    None if (new || before) && goes_on(&was, state, &reason) => {
                        was["since"].clone()
                    }
                    None => json!((recent && (new || before)).then_some(now_ms)),
                };
                let wait = json!({"state": state, "reason": reason, "since": since});
                step.insert("wait".into(), wait);
            }
            // `updatedAt` stays: the ask itself didn't change.
            let saved = match body == ask.body {
                true => Ok(ask.generation),
                false => arc.cas_update(KIND_OBLIGATIONS, &ask.id, ask.generation, &body),
            };
            match saved {
                Ok(_) => {
                    changed |= body != ask.body;
                    looked.parts.extend(seen);
                }
                // The agent changed it meanwhile, so look at what it says now.
                Err(ArcError::Conflict { .. }) => {
                    if let Some(now) = arc.get_record(KIND_OBLIGATIONS, &ask.id)? {
                        ask = now;
                        continue;
                    }
                }
                Err(ArcError::NotFound { .. }) => {}
                Err(e) => return Err(e),
            }
            break;
        }
    }
    write(bundle_root, LOOKED, &looked).map_err(|source| ArcError::Io {
        path: bundle_root.join(LOOKED),
        source,
    })?;
    Ok(changed)
}

/// Everything the open asks' rows wait for that GitHub has to be asked about.
pub(crate) fn open(arc: &ArcStore, bundle_root: &Path) -> ouro_arc::Result<BTreeSet<String>> {
    let mut cards = Cards::default();
    let asks = arc.list(KIND_OBLIGATIONS)?;
    Ok(asks
        .iter()
        .filter(|r| unfinished_ask(&r.body))
        .flat_map(|r| cards.steps(bundle_root, &r.body))
        .filter_map(|step| step.row)
        .flat_map(|row| to_ask(&row))
        .collect())
}

/// Asks GitHub about each of `open`'s waits, and keeps the answers in place of the last ones. `get`
/// reads a GitHub REST path. Trouble that passes leaves the last answer, and no trouble undoes what
/// has happened.
pub(crate) fn check(
    bundle_root: &Path,
    open: &BTreeSet<String>,
    get: Get<'_>,
) -> std::io::Result<()> {
    let mut last = Answers::read(bundle_root);
    if open.is_empty() && last.0.is_empty() {
        return Ok(());
    }
    last.0.retain(|key, _| open.contains(key));
    // Several waits often need the same page. One at a time, to go easy on what GitHub allows.
    let read = RefCell::new(BTreeMap::<String, Result<String, String>>::new());
    let get = |path: &str| -> Result<String, String> {
        if let Some(said) = read.borrow().get(path) {
            return said.clone();
        }
        let said = get(path);
        read.borrow_mut().insert(path.to_string(), said.clone());
        said
    };
    for key in open {
        let kept = match last.0.get(key) {
            Some(Ok(Some(h))) if h.stays => continue,
            kept => matches!(kept, Some(Ok(Some(_)))),
        };
        let Some(wait) = Wait::parse(key) else {
            continue;
        };
        let answer = happened(&wait, &get);
        if !answer.as_ref().is_err_and(|why| kept || passing(why)) {
            last.0.insert(key.clone(), answer);
        }
    }
    write(bundle_root, FILE, &last)
}

fn happened(wait: &Wait, get: Get<'_>) -> Result<Option<Happened>, String> {
    match wait {
        Wait::Closes(of) => Ok(ended(of, get)?.map(|(how, at_ms)| Happened {
            what: format!("{of} {how}"),
            at_ms,
            stays: false,
        })),
        Wait::Merges(of) => match ended(of, get)? {
            Some((how, at_ms)) if how == "merged" => Ok(Some(Happened {
                what: format!("{of} merged"),
                at_ms,
                stays: true,
            })),
            Some((how, _)) if how == "closed without merging" => Err(UNMERGED.into()),
            Some(_) => Err(AN_ISSUE.into()),
            None => Ok(None),
        },
        Wait::Released(of, tag) => released(of, tag.as_deref(), get),
        Wait::Day(_) => Ok(None),
    }
}

/// When the day has begun everywhere on Earth: 12 hours after it does in UTC.
fn begins(day: &str) -> Result<u64, String> {
    parse_iso8601_utc_ms(&format!("{day}T12:00:00Z")).map_err(|e| e.to_string())
}

fn line(tag: &str) -> &str {
    let found = LINE.captures(tag);
    let found = found.and_then(|c| c.get(1).or(c.get(2)));
    found.map_or(tag, |start| start.as_str())
}

/// Whether `tag` is one that `start` followed by a `*` names. `v2-*` never names `v2-alpha.3`, nor
/// `v*` `v2-2.0.1`: those are other products, whether or not they are out yet.
fn names(start: &str, tag: &str) -> bool {
    start.is_empty() || (tag.starts_with(start) && start.len() >= line(tag).len())
}

const UNMERGED: &str = "it closed without merging; look for what replaced it";
const AN_ISSUE: &str = "it's an issue; name the pull request that fixes it";

/// The first release that holds `of`, of those published since it landed.
fn released(of: &str, tag: Option<&str>, get: Get<'_>) -> Result<Option<Happened>, String> {
    let read = |path: &str| -> Result<Value, String> {
        serde_json::from_str(&get(path)?).map_err(|e| e.to_string())
    };
    let time = |v: &Value| v.as_str().and_then(|at| parse_iso8601_utc_ms(at).ok());
    let day = |v: &Value| v.as_str().and_then(|at| at.get(..10)).map(str::to_string);
    let holds = |repo: &str, sha: &str, at: &str| -> Result<bool, String> {
        let compared = read(&format!("repos/{repo}/compare/{sha}...{at}?per_page=1"))?;
        Ok(matches!(
            compared["status"].as_str(),
            Some("ahead" | "identical")
        ))
    };
    let (repo, sha, merged) = if let Some((repo, number)) = of.split_once('#') {
        let pull = match read(&format!("repos/{repo}/pulls/{number}")) {
            Err(why)
                if why.contains("HTTP 404")
                    && read(&format!("repos/{repo}/issues/{number}")).is_ok() =>
            {
                return Err(AN_ISSUE.into());
            }
            pull => pull?,
        };
        let Some(merged) = time(&pull["merged_at"]) else {
            return match time(&pull["closed_at"]) {
                Some(_) => Err(UNMERGED.into()),
                None => Ok(None),
            };
        };
        let sha = pull["merge_commit_sha"].as_str();
        let sha = sha.ok_or("GitHub didn't return its commit")?;
        (repo, sha.to_string(), Some(merged))
    } else {
        let (repo, sha) = of.split_once('@').ok_or("missing commit")?;
        // A queue that rebases gives a pull request's commits new names, and no release holds the old.
        if !holds(repo, sha, "HEAD")? {
            return Err(
                "it isn't on the default branch; name the pull request that brings it".into(),
            );
        }
        (repo, sha.to_string(), None)
    };
    let was = |name: &str, at_ms: u64| Happened {
        what: format!("{of} was released in {name}"),
        at_ms,
        stays: true,
    };
    let start = match tag.map(|tag| tag.split_once('*').ok_or(tag)) {
        Some(Err(tag)) => {
            let release = match read(&format!("repos/{repo}/releases/tags/{tag}")) {
                Err(why) if why.contains("HTTP 404") => return Ok(None),
                release => release?,
            };
            let at_ms = time(&release["published_at"]).ok_or("no release time")?;
            return Ok(holds(repo, &sha, tag)?.then(|| was(tag, at_ms)));
        }
        Some(Ok((start, _))) => Some(start),
        None => None,
    };
    let commit = read(&format!("repos/{repo}/commits/{sha}"))?;
    let made = &commit["commit"]["committer"]["date"];
    let (landed, made) = merged
        .or(time(made))
        .zip(day(made))
        .ok_or("no commit time")?;
    let mut since: Vec<(u64, String)> = Vec::new();
    let mut lines = BTreeSet::new();
    // GitHub lists releases by the day of the commit they tag, newest day first, and in no order of
    // time within a day. None that holds this one is of an earlier day than its own.
    let mut page = 0;
    let all = loop {
        page += 1;
        let releases = read(&format!("repos/{repo}/releases?per_page=100&page={page}"))?;
        let releases = releases.as_array().ok_or("GitHub didn't list releases")?;
        let out = releases.iter().filter(|r| r["draft"] != true);
        let tags = out.clone().filter_map(|r| r["tag_name"].as_str());
        lines.extend(tags.map(|tag| line(tag).to_string()));
        since.extend(
            out.filter_map(|r| Some((time(&r["published_at"])?, r["tag_name"].as_str()?.into())))
                .filter(|(at, _)| *at >= landed),
        );
        let older = |r: &Value| day(&r["created_at"]).is_some_and(|day| day < made);
        if releases.len() < 100 || releases.iter().all(older) {
            break true;
        }
        // 30 pages: this lane's agent 12-27, about two months of ouroboros's releases; a guess
        if page == 30 {
            break false;
        }
    };
    if start.is_none() && lines.len() > 1 {
        let lines: Vec<_> = lines.iter().map(|line| format!("{line}*")).collect();
        return Err(format!(
            "{repo} releases {}; say which, as `to be released in {}`",
            lines.join(" and "),
            lines[0]
        ));
    }
    since.retain(|(_, name)| start.is_none_or(|start| names(start, name)));
    since.sort_unstable();
    for (at_ms, name) in since {
        if holds(repo, &sha, &name)? {
            return Ok(Some(was(&name, at_ms)));
        }
    }
    if all {
        Ok(None)
    } else {
        Err("too many releases since to look through; name the exact one".into())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 2026-12-27T12:00:00Z.
    const NOW: u64 = 1_798_372_800_000;

    fn github(path: &str) -> Result<String, String> {
        let said = match path {
            "repos/a/tool/issues/1" => json!({"number": 1, "state": "open"}),
            "repos/a/tool/issues/3" => json!({"number": 3, "state": "closed",
                "closed_at": "2026-12-27T02:00:00Z"}),
            "repos/a/tool/pulls/2" => json!({"merged_at": "2026-12-25T09:00:00Z",
                "closed_at": "2026-12-25T09:00:00Z", "merge_commit_sha": "c2"}),
            "repos/a/tool/pulls/4" => json!({"merged_at": null, "closed_at": null}),
            "repos/a/tool/pulls/5" => {
                json!({"merged_at": null, "closed_at": "2026-12-26T12:00:00Z"})
            }
            "repos/a/tool/pulls/6" => json!({"merged_at": "2026-12-27T11:00:00Z",
                "closed_at": "2026-12-27T11:00:00Z", "merge_commit_sha": "c6"}),
            "repos/a/tool/issues/2" => json!({"number": 2, "state": "closed",
                "pull_request": {"merged_at": "2026-12-25T09:00:00Z"}}),
            "repos/a/tool/issues/5" => json!({"number": 5, "state": "closed",
                "closed_at": "2026-12-26T12:00:00Z", "pull_request": {"merged_at": null}}),
            "repos/a/tool/commits/c2"
            | "repos/a/tool/commits/abcdef1"
            | "repos/b/one/commits/c2"
            | "repos/c/many/commits/c1" => {
                json!({"commit": {"committer": {"date": "2026-12-25T09:00:00Z"}}})
            }
            "repos/a/tool/commits/c6" => {
                json!({"commit": {"committer": {"date": "2026-12-27T10:00:00Z"}}})
            }
            "repos/a/tool/releases/tags/v3" => json!({"published_at": "2026-12-25T12:00:00Z"}),
            "repos/a/tool/compare/abcdef1...v2-4?per_page=1" => json!({"status": "ahead"}),
            "repos/a/tool/compare/abcdef1...v2-3?per_page=1" => json!({"status": "diverged"}),
            // A day with more releases than a page holds, in no order of time.
            "repos/c/many/pulls/1" => json!({"merged_at": "2026-12-25T10:00:00Z",
                "closed_at": "2026-12-25T10:00:00Z", "merge_commit_sha": "c1"}),
            "repos/c/many/releases?per_page=100&page=1" => (0..100)
                .map(|n| {
                    json!({"tag_name": format!("v0.1.0-alpha.{n}"), "draft": false,
                        "created_at": "2026-12-25T01:00:00Z",
                        "published_at": "2026-12-25T02:00:00Z"})
                })
                .collect(),
            "repos/c/many/releases?per_page=100&page=2" => json!([{"tag_name": "v2-alpha.7",
                "draft": false, "created_at": "2026-12-25T09:30:00Z",
                "published_at": "2026-12-25T11:00:00Z"}]),
            "repos/c/many/compare/c1...v2-alpha.7?per_page=1" => json!({"status": "ahead"}),
            // The newest is a draft, and the oldest came before the merge.
            "repos/a/tool/releases?per_page=100&page=1" => json!([
                {"tag_name": "v9", "draft": true, "published_at": null},
                {"tag_name": "v2-4", "draft": false, "published_at": "2026-12-26T12:00:00Z"},
                {"tag_name": "v3", "draft": false, "published_at": "2026-12-25T12:00:00Z"},
                {"tag_name": "v2-3", "draft": false, "published_at": "2026-12-25T10:00:00Z"},
                {"tag_name": "v2", "draft": false, "published_at": "2026-12-24T10:00:00Z"},
            ]),
            "repos/b/one/pulls/2" => json!({"merged_at": "2026-12-25T09:00:00Z",
                "closed_at": "2026-12-25T09:00:00Z", "merge_commit_sha": "c2"}),
            "repos/b/one/releases?per_page=100&page=1" => json!([
                {"tag_name": "v1.10.0", "draft": false, "published_at": "2026-12-26T12:00:00Z"},
                {"tag_name": "v1.9.1", "draft": false, "published_at": "2026-12-25T12:00:00Z"},
            ]),
            "repos/b/one/compare/c2...v1.9.1?per_page=1" => json!({"status": "ahead"}),
            "repos/a/tool/compare/abcdef1...HEAD?per_page=1" => json!({"status": "ahead"}),
            "repos/a/tool/compare/abcdef2...HEAD?per_page=1" => json!({"status": "diverged"}),
            // Published after the merge, but from a branch without it.
            "repos/a/tool/compare/c2...v2-3?per_page=1" => json!({"status": "diverged"}),
            "repos/a/tool/compare/c2...v3?per_page=1" => json!({"status": "ahead"}),
            "repos/a/tool/compare/c2...v2-4?per_page=1" => json!({"status": "identical"}),
            other => return Err(format!("gh: Not Found (HTTP 404) {other}")),
        };
        Ok(said.to_string())
    }

    fn row(state: &str, evidence: &str) -> CardRow {
        CardRow {
            id: "site/art#ship".into(),
            state: RowState::Recorded(state.into()),
            gone: false,
            evidence: Some(evidence.into()),
            paused: false,
            needs_notice: false,
            wait: None,
        }
    }

    #[test]
    fn a_wait_is_over_only_when_all_it_names_has_happened() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let stands = |evidence: &str| {
            let row = row("in progress", evidence);
            let open: BTreeSet<_> = to_ask(&row).into_iter().collect();
            check(dir.path(), &open, &github).unwrap();
            Answers::read(dir.path()).of(&row, NOW)
        };
        let over = |s: &str| Some(RowWait::Over(s.into()));
        let left = |s: &str| Some(RowWait::For(s.into()));
        let unknown = |s: &str| Some(RowWait::Unknown(s.into()));
        for (evidence, is) in [
            // The fix was released two days before, while the issue stays open for more testing.
            (
                "Fixed. Waits for b/one#2 to be released.",
                over("b/one#2 was released in v1.9.1 2d ago"),
            ),
            (
                "waits for a/tool#2 to be released in v*",
                over("a/tool#2 was released in v3 2d ago"),
            ),
            // Two products are released there, and only one of them holds the fix.
            (
                "waits for a/tool#2 to be released",
                unknown(
                    "a/tool#2 to be released, which can't be checked: a/tool releases v* and v2-*; \
                     say which, as `to be released in v*`",
                ),
            ),
            (
                "waits for a/tool#1 to be released",
                unknown(
                    "a/tool#1 to be released, which can't be checked: it's an issue; name the pull \
                     request that fixes it",
                ),
            ),
            (
                "waits for a/tool@abcdef2 to be released in v2-*",
                unknown(
                    "a/tool@abcdef2 to be released in v2-*, which can't be checked: it isn't on the \
                     default branch; name the pull request that brings it",
                ),
            ),
            ("`waits for a/tool#3`", over("a/tool#3 closed 10h ago")),
            (
                "waits for a/tool#3, then tell Sam",
                over("a/tool#3 closed 10h ago"),
            ),
            (
                "waits for a/tool#3 (its release, not its merge)",
                Some(RowWait::Words),
            ),
            ("waits for a/tool#1", left("a/tool#1 to close")),
            // Merged, but the release that holds it isn't out.
            (
                "waits for a/tool#6 to be released in v*",
                left("a/tool#6 to be released in v*"),
            ),
            (
                "waits for a/tool#4 to be released",
                left("a/tool#4 to be released"),
            ),
            (
                "waits for a/tool#5 to be released",
                unknown(
                    "a/tool#5 to be released, which can't be checked: it closed without merging; \
                     look for what replaced it",
                ),
            ),
            (
                "waits for a/tool#5",
                over("a/tool#5 closed without merging 24h ago"),
            ),
            (
                "waits for a/tool#5 to merge",
                unknown(
                    "a/tool#5 to merge, which can't be checked: it closed without merging; look \
                     for what replaced it",
                ),
            ),
            ("waits for a/tool#2 to land", over("a/tool#2 merged 2d ago")),
            (
                "waits for a/tool#2 to be released in v3",
                over("a/tool#2 was released in v3 2d ago"),
            ),
            (
                "waits for a/tool#2 to be released in v4",
                left("a/tool#2 to be released in v4"),
            ),
            // Only the other product is out, and it is on the second page.
            (
                "waits for c/many#1 to be released",
                unknown(
                    "c/many#1 to be released, which can't be checked: c/many releases v* and \
                     v2-alpha.*; say which, as `to be released in v*`",
                ),
            ),
            (
                "waits for c/many#1 to be released in v2-*",
                left("c/many#1 to be released in v2-*"),
            ),
            (
                "waits for c/many#1 to be released in v2-alpha.*",
                over("c/many#1 was released in v2-alpha.7 2d ago"),
            ),
            (
                "waits for a/tool@abcdef1 to be released in v2-*; then tell Sam",
                over("a/tool@abcdef1 was released in v2-4 24h ago"),
            ),
            (
                "waiting for https://github.com/a/tool/issues/3 to close",
                over("a/tool#3 closed 10h ago"),
            ),
            (
                "waits for 2026-12-27 and a/tool#3",
                over("a/tool#3 closed 10h ago, 2026-12-27 has begun"),
            ),
            (
                "waits for a/tool#3, a/tool#1 and 2026-12-28",
                left("a/tool#1 to close, 2026-12-28"),
            ),
            // One ending at the end is for all of them: #6 has merged but isn't released.
            (
                "waits for a/tool#6 and a/tool#2 to be released in v*",
                left("a/tool#6 to be released in v*"),
            ),
            (
                "waits for a/tool#5, 2026-12-27, a/tool#2 to merge",
                unknown(
                    "a/tool#5 to merge, which can't be checked: it closed without merging; look \
                     for what replaced it",
                ),
            ),
            (
                "waits for a/tool#2 to merge and a/tool#3",
                over("a/tool#3 closed 10h ago, a/tool#2 merged 2d ago"),
            ),
            (
                "waits for a/tool#7 to be released",
                unknown(
                    "a/tool#7 to be released, which can't be checked: \
                     gh: Not Found (HTTP 404) repos/a/tool/pulls/7",
                ),
            ),
            // These are for a person or the agent to judge.
            ("waits for a/tool#3's tests to finish", Some(RowWait::Words)),
            ("waits for a/tool#3 to feel right", Some(RowWait::Words)),
            (
                "waits for a/tool#3; waits for Sam's answer",
                Some(RowWait::Words),
            ),
            ("waits for #3", Some(RowWait::Words)),
            (
                "waits for a/tool#2 to be released in v2-*.8",
                Some(RowWait::Words),
            ),
            ("waits for a/tool@abcdef1", Some(RowWait::Words)),
            ("has been waiting for a/tool#1", left("a/tool#1 to close")),
            // Only the first part of each has happened.
            (
                "waits for a/tool#6 to merge, then to be released in v*",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#3, then for a/tool#6 to be released",
                Some(RowWait::Words),
            ),
            ("waits for a/tool#3; and a/tool#1", Some(RowWait::Words)),
            ("waits for a/tool#3; and Sam's answer", Some(RowWait::Words)),
            (
                "waits for a/tool#6 to merge and then be released in v*",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#6 to merge, then the release",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#6 to merge. Then to be released",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#3; also needs Sam's ok",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#3, then Sam's answer",
                Some(RowWait::Words),
            ),
            // What comes next isn't part of the wait.
            (
                "waits for a/tool#3; and tell Sam",
                over("a/tool#3 closed 10h ago"),
            ),
            ("(waits for a/tool#3)", over("a/tool#3 closed 10h ago")),
            (
                "waits for a/tool#3, then tell Sam",
                over("a/tool#3 closed 10h ago"),
            ),
            (
                "waits for a/tool#3; and then tell Sam",
                over("a/tool#3 closed 10h ago"),
            ),
            // The same wait in other words.
            ("waits on a/tool#3", over("a/tool#3 closed 10h ago")),
            ("wait  for a/tool#3", over("a/tool#3 closed 10h ago")),
            ("awaiting a/tool#1", left("a/tool#1 to close")),
            ("Fixed; await a/tool#1", left("a/tool#1 to close")),
            ("must wait for a/tool#1", left("a/tool#1 to close")),
            ("it has to wait for a/tool#1", left("a/tool#1 to close")),
            ("isn't just waiting for a/tool#3", Some(RowWait::Words)),
            ("waits until 2026-12-28", left("2026-12-28")),
            ("waits until a/tool#3 closes", Some(RowWait::Words)),
            ("Code done waiting for a/tool#3", Some(RowWait::Words)),
            ("not done waiting for a/tool#3", Some(RowWait::Words)),
            ("hasn't stopped waiting for a/tool#3", Some(RowWait::Words)),
            // More of the wait may be left.
            (
                "waits for a/tool#6 to merge, then release in v*",
                Some(RowWait::Words),
            ),
            (
                "waits for a/tool#3; release not out yet",
                Some(RowWait::Words),
            ),
            ("waits for a/tool#3; review from Sam", Some(RowWait::Words)),
            (
                "waits for a/tool#3. Needs Sam's ok as well",
                Some(RowWait::Words),
            ),
            ("(waits for a/tool#3), then a/tool#1", Some(RowWait::Words)),
            (
                "waits for a/tool#3, then tell Sam once released",
                Some(RowWait::Words),
            ),
            (
                "Blocked on Sam's answer; waits for a/tool#3",
                Some(RowWait::Words),
            ),
            ("Needs Sam's ok. Waits for a/tool#3", Some(RowWait::Words)),
            (
                "Not before 2027-01-04; waits for a/tool#3",
                Some(RowWait::Words),
            ),
            (
                "tell them once a/tool#3 is out; waits for a/tool#3",
                over("a/tool#3 closed 10h ago"),
            ),
            (
                "Fixed. It needs to wait for a/tool#1",
                left("a/tool#1 to close"),
            ),
            // The first wait is past, and another goes on.
            (
                "was waiting for a/tool#6 to merge, now for its release",
                Some(RowWait::Words),
            ),
            (
                "no longer waits for a/tool#3 but for a/tool#1",
                Some(RowWait::Words),
            ),
            (
                "was waiting for a/tool#3 and still is",
                Some(RowWait::Words),
            ),
            (
                "was waiting for a/tool#3; now waits for a/tool#1",
                left("a/tool#1 to close"),
            ),
            (
                "Sam still has to approve. Waits for a/tool#3",
                Some(RowWait::Words),
            ),
            (
                "Sam's answer first; then waits for a/tool#3",
                Some(RowWait::Words),
            ),
            // It waits, in words nothing here can check.
            ("On hold until 2027-01-04", Some(RowWait::Words)),
            ("Pending Sam's ok", Some(RowWait::Words)),
            ("Not before 2027-01-04", Some(RowWait::Words)),
            ("waits only for a/tool#3", Some(RowWait::Words)),
            ("waiting to hear from Sam", Some(RowWait::Words)),
            ("waits to be released", Some(RowWait::Words)),
            ("blocked on a/tool#3", Some(RowWait::Words)),
            // It may be waiting, or not.
            ("I'll wait for a/tool#3", Some(RowWait::Words)),
            ("the plan is to wait for a/tool#3", Some(RowWait::Words)),
            ("tests wait for a/tool#3", Some(RowWait::Words)),
            ("nothing needs to wait for a/tool#3", Some(RowWait::Words)),
            ("nobody has to wait for a/tool#3", Some(RowWait::Words)),
            (
                "doesn't really need to wait for a/tool#3",
                Some(RowWait::Words),
            ),
            ("had to stop and wait for a/tool#3", Some(RowWait::Words)),
            ("isn't currently waiting for a/tool#3", Some(RowWait::Words)),
            ("merged without waiting for a/tool#3", Some(RowWait::Words)),
            ("was still waiting for a/tool#3", Some(RowWait::Words)),
            // Nothing here is waiting.
            ("had been waiting for a/tool#3", None),
            ("no longer waits for a/tool#3", None),
            ("isn't waiting for a/tool#3", None),
            ("hasn't been waiting for a/tool#3", None),
            ("hasn't yet been waiting for a/tool#3", None),
            ("no need to wait for a/tool#1", None),
            ("doesn't have to wait for a/tool#1", None),
            ("no longer has to wait for a/tool#1", None),
            ("had to wait for a/tool#1, then shipped", None),
            ("has not been waiting for a/tool#3", None),
            ("a/tool#3 merged on 2026-12-20", None),
        ] {
            assert_eq!(stands(evidence), is, "{evidence}");
        }
        let done = row("delivered", "waits for a/tool#3");
        assert_eq!(Answers::default().of(&done, NOW), None);
    }

    #[test]
    fn a_passing_fault_keeps_the_last_answer_and_a_new_wait_says_it_is_unchecked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let (old, new) = (
            row("pending", "waits for a/tool#3"),
            row("pending", "waits for a/b#8"),
        );
        let open = |rows: &[&CardRow]| -> BTreeSet<String> {
            rows.iter().flat_map(|row| to_ask(row)).collect()
        };
        check(dir.path(), &open(&[&old]), &github).unwrap();
        let fails = |_: &str| Err("error connecting to api.github.com".to_string());
        check(dir.path(), &open(&[&old, &new]), &fails).unwrap();
        let answers = Answers::read(dir.path());
        let over = RowWait::Over("a/tool#3 closed 10h ago".into());
        assert_eq!(answers.of(&old, NOW), Some(over));
        let unchecked = RowWait::For("a/b#8 to close (not checked yet)".into());
        assert_eq!(answers.of(&new, NOW), Some(unchecked));
        // An expired sign-in doesn't undo it either, and a release is never asked about again.
        let shipped = row("pending", "waits for b/one#2 to be released");
        check(dir.path(), &open(&[&old, &shipped]), &github).unwrap();
        let refused = |path: &str| {
            assert!(!path.contains("b/one"), "{path}");
            Err("HTTP 401: Bad credentials".to_string())
        };
        check(dir.path(), &open(&[&old, &shipped]), &refused).unwrap();
        for row in [&old, &shipped] {
            let stands = Answers::read(dir.path()).of(row, NOW);
            assert!(matches!(stands, Some(RowWait::Over(_))), "{stands:?}");
        }
        // An answer nobody waits for any more is not kept.
        check(dir.path(), &BTreeSet::new(), &github).unwrap();
        assert_eq!(Answers::read(dir.path()), Answers::default());
    }

    /// Housesitter reads these from the asks themselves (#5263), so their names and shape stay.
    #[test]
    fn each_part_left_says_how_its_wait_stands_and_since_when() {
        const HOUR: u64 = 60 * 60 * 1000;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("desk/trips/boat")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        let arc = ArcStore::open_bundle(root).unwrap();
        let card = |rows: &[(&str, &str)]| {
            let row = |(id, evidence): &(&str, &str)| {
                format!("| {id} | - | - | in progress | {evidence} |\n")
            };
            let rows: String = rows.iter().map(row).collect();
            let text = format!(
                "---\nstatus: processing\n---\n## Steps\n\n\
                 | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n{rows}"
            );
            std::fs::write(root.join("desk/trips/boat/task.md"), text).unwrap();
        };
        let ask = |parts: &[&str], made: &str| {
            let steps: Vec<_> = parts.iter().map(|id| json!({"step": id})).collect();
            json!({"status": "asked", "origin": {"friendId": "friend-owner"},
                "words": "fix the boat", "keptBy": "trips/boat", "steps": steps,
                "createdAt": made, "updatedAt": made})
        };
        let answers = |of: Value| {
            std::fs::write(root.join(FILE), of.to_string()).unwrap();
        };
        let body = |id: &str| arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap().body;
        let wait = |n: usize| body("boat")["steps"][n].get("wait").cloned();
        let is = |state: &str, reason: &str, since: Option<u64>| {
            Some(json!({"state": state, "reason": reason, "since": since}))
        };
        let closed = json!({"Ok": {"what": "a/tool#3 closed", "at_ms": NOW - 10 * HOUR}});

        let old = ask(
            &["fix", "sam", "sail", "paint", "gone"],
            "2026-12-20T09:00:00Z",
        );
        arc.put_record(KIND_OBLIGATIONS, "boat", &old).unwrap();
        answers(
            json!({"a/tool#1 to close": {"Ok": null}, "a/tool#4 to close": {"Ok": null},
            "a/tool#3 to close": closed}),
        );
        let sam = ("sam", "waits for Sam's answer");
        let both = ("fix", "waits for a/tool#1 and a/tool#4");
        card(&[
            both,
            sam,
            ("sail", "waits for a/tool#3 and 2026-12-27"),
            ("paint", "first coat is on"),
        ]);
        assert!(record(&arc, root, NOW).unwrap());
        // These were there before anyone looked, so nobody knows since when. What ended one tells.
        let two = "a/tool#1 to close, a/tool#4 to close";
        assert_eq!(wait(0), is("waiting", two, None));
        assert_eq!(wait(1), is("unknown", "waits for Sam's answer", None));
        assert_eq!(
            wait(2),
            is("ready", "a/tool#3 closed, 2026-12-27 has begun", Some(NOW))
        );
        // Neither a row without a wait nor a part without a row reads as waiting.
        assert_eq!((wait(3), wait(4)), (None, None));
        assert_eq!(body("boat")["updatedAt"], "2026-12-20T09:00:00Z");

        // Nothing is written while nothing changes, though time passes.
        assert!(!record(&arc, root, NOW + HOUR).unwrap());

        // Waits first seen since the last look, on a part it saw and on one added to the card.
        let paint = ("paint", "waits for 2027-01-04");
        card(&[sam, both, paint, ("gone", "waits for a/tool#1")]);
        assert!(record(&arc, root, NOW + 2 * HOUR).unwrap());
        let first = Some(NOW + 2 * HOUR);
        assert_eq!(wait(2), None);
        assert_eq!(wait(3), is("waiting", "2027-01-04", first));
        assert_eq!(wait(4), is("waiting", "a/tool#1 to close", first));

        // One of two things happens: still the same wait. Another thing instead: a new one.
        let more = ("paint", "waits for a/tool#1 and a/tool#4");
        card(&[sam, more, both]);
        record(&arc, root, NOW + 3 * HOUR).unwrap();
        assert_eq!(wait(3), is("waiting", two, Some(NOW + 3 * HOUR)));
        answers(json!({"a/tool#1 to close": closed, "a/tool#4 to close": {"Ok": null}}));
        record(&arc, root, NOW + 4 * HOUR).unwrap();
        let rest = "a/tool#4 to close";
        assert_eq!(wait(3), is("waiting", rest, Some(NOW + 3 * HOUR)));
        assert_eq!(wait(0), is("waiting", rest, None));

        // It ends, and starts again in the same words: a new start.
        let ended = json!({"Ok": {"what": "a/tool#4 closed", "at_ms": NOW + 4 * HOUR + 7}});
        answers(json!({"a/tool#1 to close": closed, "a/tool#4 to close": ended}));
        record(&arc, root, NOW + 5 * HOUR).unwrap();
        let over = "a/tool#3 closed, a/tool#4 closed";
        assert_eq!(wait(0), is("ready", over, Some(NOW + 4 * HOUR + 7)));
        answers(json!({"a/tool#1 to close": closed, "a/tool#4 to close": {"Ok": null}}));
        record(&arc, root, NOW + 6 * HOUR).unwrap();
        assert_eq!(wait(0), is("waiting", rest, Some(NOW + 6 * HOUR)));

        // Not asked about yet, so it isn't known to be waiting.
        card(&[sam, ("fix", "waits for a/tool#9")]);
        record(&arc, root, NOW + 7 * HOUR).unwrap();
        let unasked = "a/tool#9 to close, which hasn't been checked yet";
        assert_eq!(wait(0), is("unknown", unasked, Some(NOW + 7 * HOUR)));

        // Nobody looked for a day, so a wait that began meanwhile began at an unknown time.
        card(&[("sam", "waits for Sam's key"), both]);
        record(&arc, root, NOW + 31 * HOUR).unwrap();
        assert_eq!(wait(1), is("unknown", "waits for Sam's key", None));

        // A card that can't be read says nothing, and what comes back may have been there all along.
        std::fs::write(
            root.join("desk/trips/boat/task.md"),
            "## Steps\n\n| broken |\n",
        )
        .unwrap();
        record(&arc, root, NOW + 32 * HOUR).unwrap();
        assert_eq!(wait(0), None);
        // The same when the whole card is away, however often that is seen.
        std::fs::remove_file(root.join("desk/trips/boat/task.md")).unwrap();
        record(&arc, root, NOW + 32 * HOUR + 1).unwrap();
        record(&arc, root, NOW + 32 * HOUR + 2).unwrap();
        card(&[both, sam]);
        record(&arc, root, NOW + 33 * HOUR).unwrap();
        assert_eq!(wait(0), is("waiting", rest, None));

        // A finished part has none, and an ask made since the last look can't have waited before it.
        let mut now = arc.get_record(KIND_OBLIGATIONS, "boat").unwrap().unwrap();
        now.body["steps"][0]["done"] = json!("fixed");
        arc.cas_update(KIND_OBLIGATIONS, "boat", now.generation, &now.body)
            .unwrap();
        let new = ask(&["fix"], "2026-12-28T21:30:00Z");
        arc.put_record(KIND_OBLIGATIONS, "new", &new).unwrap();
        record(&arc, root, NOW + 34 * HOUR).unwrap();
        assert_eq!(wait(0), None);
        assert_eq!(
            body("new")["steps"][0].get("wait").cloned(),
            is("waiting", rest, Some(NOW + 34 * HOUR))
        );

        // A part moved to another row doesn't take over the first one's start.
        card(&[both, ("other", "waits for a/tool#4")]);
        let mut now = arc.get_record(KIND_OBLIGATIONS, "new").unwrap().unwrap();
        now.body["steps"][0]["keptBy"] = json!("trips/boat#other");
        arc.cas_update(KIND_OBLIGATIONS, "new", now.generation, &now.body)
            .unwrap();
        record(&arc, root, NOW + 35 * HOUR).unwrap();
        let moved = body("new")["steps"][0].get("wait").cloned();
        assert_eq!(moved, is("waiting", rest, None));

        // Nothing is left on an ask that closed.
        let mut now = arc.get_record(KIND_OBLIGATIONS, "new").unwrap().unwrap();
        now.body["status"] = json!("moot");
        arc.cas_update(KIND_OBLIGATIONS, "new", now.generation, &now.body)
            .unwrap();
        assert!(record(&arc, root, NOW + 36 * HOUR).unwrap());
        assert_eq!(body("new")["steps"][0].get("wait"), None);
    }

    /// The tests above call `check` themselves; this one sees that the daemon does.
    #[test]
    fn the_schedulers_sweep_asks_about_the_rows_of_open_asks() {
        use crate::Daemon;
        use crate::heart::scheduler::{BackgroundScheduler, SchedulerConfig};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent.ouro");
        let card = root.join("desk/trips/boat");
        std::fs::create_dir_all(&card).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let config = json!({"name": "agent", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        std::fs::write(
            card.join("task.md"),
            "---\nstatus: processing\n---\n## Steps\n\n\
             | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
             | fix | - | - | in progress | waits for a/tool#3 |\n",
        )
        .unwrap();
        let clock = Arc::new(ouro_core::exec::ManualClock::new(NOW));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let ask = json!({"status": "asked", "origin": {"friendId": "friend-owner"},
            "words": "fix the boat tool", "keptBy": "trips/boat", "steps": [{"step": "fix"}]});
        let arc = daemon.arc_store().unwrap();
        arc.put_record(KIND_OBLIGATIONS, "boat", &ask).unwrap();
        let model = Arc::new(crate::synthetic::SyntheticModel);
        let mut scheduler = BackgroundScheduler::new(daemon, model, SchedulerConfig::default());
        scheduler.github = github;
        scheduler.tick();
        let fix = row("in progress", "waits for a/tool#3");
        let over = Some(RowWait::Over("a/tool#3 closed 10h ago".into()));
        // It asks on a thread of its own. 30 s: this lane's agent 12-27, for a busy runner; a guess
        let comes_to = |is: &dyn Fn(&Answers) -> bool| {
            for _ in 0..600 {
                if is(&Answers::read(&root)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("{:?}", Answers::read(&root));
        };
        comes_to(&|answers| answers.of(&fix, NOW) == over);
        // It then says so on the part, for programs that read the ask from outside a turn.
        comes_to(&|_| {
            let boat = arc.get_record(KIND_OBLIGATIONS, "boat").unwrap().unwrap();
            boat.body["steps"][0]["wait"]
                == json!({"state": "ready", "reason": "a/tool#3 closed",
                    "since": NOW - 10 * 60 * 60 * 1000})
        });
        // Once nothing waits for it, it is dropped, so that a later ask doesn't read an old answer.
        let mut closed = arc.get_record(KIND_OBLIGATIONS, "boat").unwrap().unwrap();
        closed.body["status"] = json!("kept");
        arc.cas_update(KIND_OBLIGATIONS, "boat", closed.generation, &closed.body)
            .unwrap();
        // The first check may still hold the lock for a moment, so look more than once.
        comes_to(&|answers| {
            clock.advance(61 * 60 * 1000);
            scheduler.tick();
            *answers == Answers::default()
        });
    }
}
