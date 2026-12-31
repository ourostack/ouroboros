//! Notes that are true only for a while: `until owner/repo#12 lands`, `when #12 merges` on a card,
//! `not before 2027-01-04`.
//!
//! Each heartbeat reads the psyche, the next step of every live card and the open promises for
//! those words, asks GitHub and the calendar whether the wait is over, and hears of each note
//! that is past it. A psyche line that says `Drop this line once owner/repo#12 merges` is deleted
//! when it has, with a diary line. Nothing is stored: the note is the record.

use super::obligations::{PROMISE_KINDS, card_field};
use ouro_arc::{ArcStore, day_from_ms, format_iso8601_utc, lifecycle_open, parse_iso8601_utc_ms};
use ouro_mind::now::ago;
use ouro_mind::{DeskKind, DeskRecord};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const HOUR_MS: u64 = 60 * 60 * 1000;

/// A pull request or issue, by link, `owner/repo#12`, `repo#12` or `#12`.
const REF: &str = r"(?:https://github\.com/)?(?:[\w-]+/)?[\w.-]*(?:#|/pull/|/issues/)\d+";

#[allow(clippy::expect_used)] // Fixed patterns; the tests run them all.
pub(crate) fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}

/// Match what the note waits for, not a detail further on like the build a report comes from.
static ON_REFS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        "(?i)\\b(?:until|once|when|not before|this line after)\\s+(?:both )?\
        (?:(?:the )?(?:revert|merge) of )?(?:(?:the |my |your )?(?:PR|pull request|issue)s? )?[\\[*`]*\
        (?P<refs>{REF}(?:(?:, and |, | and ){REF})*)"
    ))
});
/// What follows a reference when the wait is for something its merge doesn't settle: `#12's review`,
/// `#12 tests finish`, `#12 merges and is released`. Only as far as the wait's own clause goes.
static LATER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(?:\]\([^)\s]*\))?(?:['’]s (?P<own>\w+)|[^.;:,(]{0,40}?\b(?:released|published|installed|deploys|deployed|live|tests|checks)\b)",
    )
});
static ON_DAY: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)\b(?:until|by|through|this line after|(?P<from>not before\b[^.;:(]{0,60}?))\s+(?P<day>\d{4}-\d\d-\d\d)",
    )
});
/// A sentence that says to drop its line.
const DROP: &str = r"(?i)(?:^|[.!?;(]\s*|- )(?:drop|delete|remove) this line\b";
static DROPS: LazyLock<Regex> = LazyLock::new(|| pattern(DROP));
/// The only sentences that delete one: nothing else in them can change what they wait for.
static DROP_WHEN: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"{DROP} (?:(?:once|when|after) (?P<refs>{REF}(?:(?:, and |, | and ){REF})*) (?:merges?|lands?|closes?)|after (?P<day>\d{{4}}-\d\d-\d\d))\s*(?:[.)]|$)"
    ))
});
static ONE_REF: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?:(?P<owner>[\w-]+)/)?(?P<repo>[\w.-]*)(?:#|/pull/|/issues/)(?P<n>\d+)")
});
/// A repository a card's frontmatter names.
static CARD_REPO: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?:name: ['"]?|github\.com/)([\w-]+/[\w.-]+)"#));
/// How a pull request or issue ended and when, `None` only for a confirmed open one.
pub(crate) type Ended = Result<Option<(String, u64)>, String>;

/// A standalone reference has no surrounding card to supply the owner or repository.
pub(super) fn github_ref(raw: &str) -> Option<String> {
    let name = raw.strip_prefix("https://github.com/").unwrap_or(raw);
    let c = ONE_REF.captures(name)?;
    let (owner, repo, number) = (c.name("owner")?.as_str(), &c["repo"], &c["n"]);
    if &c[0] != name
        || !name.is_ascii()
        || matches!(repo, "" | "." | "..")
        || number.parse::<u64>().ok()? == 0
        || name.contains('#') != (raw == name)
    {
        return None;
    }
    Some(format!("{owner}/{repo}#{number}"))
}

/// One note past what it waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Past {
    /// Where it is: `psyche/TACIT.md:52`, `card track/slug` or `promise [id]`.
    pub place: String,
    /// The words it waits in and what became of that, the same for as long as it stays so.
    pub what: String,
    /// How long ago, when known.
    pub ago: Option<String>,
}

impl std::fmt::Display for Past {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.place, self.what)?;
        self.ago.iter().try_for_each(|ago| write!(f, " {ago} ago"))
    }
}

struct Note {
    place: String,
    text: String,
    /// The repositories a bare `#12` in it can mean.
    repos: BTreeSet<String>,
    /// It is a line of this psyche file, which the agent may have said to drop.
    file: Option<std::path::PathBuf>,
    /// Its days are its to keep. A promise's due date is told already.
    dated: bool,
}

fn notes(arc: &ArcStore, root: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    let entries = |dir: &Path| {
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        paths.sort();
        paths
    };
    let name = |p: &Path| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    for path in entries(&root.join("psyche")) {
        if path.extension().is_none_or(|e| e != "md") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        notes.extend(text.lines().enumerate().map(|(i, line)| Note {
            place: format!("psyche/{}:{}", name(&path), i + 1),
            text: line.into(),
            repos: BTreeSet::new(),
            file: Some(path.clone()),
            dated: true,
        }));
    }
    for (_, desk) in ouro_mind::bundle::desk_roots(root) {
        for dir in entries(&desk).iter().flat_map(|track| entries(track)) {
            let Ok(card) = std::fs::read_to_string(dir.join("task.md")) else {
                continue;
            };
            if ["done", "cancelled", "paused"].contains(&card_field(&card, "status").as_str()) {
                continue;
            }
            let head = card.split("---").nth(1).unwrap_or_default();
            let repos = CARD_REPO.captures_iter(head);
            let repos: BTreeSet<String> = repos
                .map(|c| c[1].trim_end_matches(".git").to_string())
                .collect();
            let track = dir.parent().map(name).unwrap_or_default();
            let steps = card.lines().filter(|l| l.starts_with("**Next step:**"));
            notes.extend(steps.map(|line| Note {
                place: format!("card {track}/{}", name(&dir)),
                text: line.into(),
                repos: repos.clone(),
                file: None,
                dated: true,
            }));
        }
    }
    for kind in PROMISE_KINDS {
        for r in arc.list(kind).unwrap_or_default() {
            if lifecycle_open(kind, &r.body) == Some(true) {
                notes.push(Note {
                    place: format!("promise [{}]", r.id),
                    text: r.body["content"].as_str().unwrap_or_default().into(),
                    repos: BTreeSet::new(),
                    file: None,
                    dated: false,
                });
            }
        }
    }
    notes
}

/// The waits in `text` that end when their references do.
fn on_refs(text: &str) -> impl Iterator<Item = regex::Captures<'_>> {
    let settled_by_it = |c: &regex::Captures<'_>| {
        let after = c.get(0).map_or("", |m| &text[m.end()..]);
        LATER.captures(after).is_none_or(|later| {
            let own = later.name("own").map(|w| w.as_str().to_lowercase());
            own.is_some_and(|w| ["merged", "merge", "landed", "closed"].contains(&w.as_str()))
        })
    };
    ON_REFS.captures_iter(text).filter(settled_by_it)
}

/// Only a bare number can be tried in several repositories, and only on its own card.
fn candidates(
    c: &regex::Captures<'_>,
    here: &BTreeSet<String>,
    known: &BTreeSet<String>,
) -> Vec<String> {
    let (repo, n) = (&c["repo"], &c["n"]);
    if let Some(owner) = c.name("owner") {
        return vec![format!("{}/{repo}#{n}", owner.as_str())];
    }
    if repo.is_empty() {
        return here.iter().map(|r| format!("{r}#{n}")).collect();
    }
    let mut named = known.iter().filter(|full| {
        full.split_once('/')
            .is_some_and(|(_, r)| r.eq_ignore_ascii_case(repo))
    });
    match (named.next(), named.next()) {
        (Some(only), None) => vec![format!("{only}#{n}")],
        _ => Vec::new(),
    }
}

/// The only repository there is, or one confirmed issue or pull request and a confirmed absence in
/// every other repository.
fn bare_number<'a>(
    names: &'a [String],
    found: &BTreeMap<&String, Ended>,
    rules_out: &mut impl FnMut(&str, u64) -> Result<bool, String>,
) -> Result<Option<&'a String>, String> {
    if let [only] = names {
        return Ok(Some(only));
    }
    let mut matches = names.iter().filter(|name| found[*name].is_ok());
    let only = matches.next();
    if matches.next().is_some() {
        return Ok(None);
    }
    if let Some(why) = names.iter().find_map(|name| {
        found[name]
            .as_ref()
            .err()
            .filter(|why| exhausted_files(why))
    }) {
        return Err(why.clone());
    }
    let Some(only) = only else { return Ok(None) };
    // GitHub also returns 404 for a repository the caller can't see.
    for name in names {
        let Err(why) = &found[name] else { continue };
        let Some((repo, number)) = name.split_once('#') else {
            return Ok(None);
        };
        let Ok(number) = number.parse() else {
            return Ok(None);
        };
        if !why.ends_with("(HTTP 404)") {
            return Ok(None);
        }
        match rules_out(repo, number) {
            Ok(true) => {}
            Err(why) if exhausted_files(&why) => return Err(why),
            _ => return Ok(None),
        }
    }
    Ok(Some(only))
}

/// The notes past what they waited for, as of `now_ms`, once the lines that said to drop them
/// are gone. `get` reads a GitHub REST path.
pub(crate) fn past(
    arc: &ArcStore,
    root: &Path,
    now_ms: u64,
    get: &(dyn Fn(&str) -> Result<String, String> + Sync),
) -> Vec<Past> {
    let notes = notes(arc, root);
    let mut known: BTreeSet<String> = notes.iter().flat_map(|n| n.repos.clone()).collect();
    for c in notes.iter().flat_map(|n| ONE_REF.captures_iter(&n.text)) {
        if let Some(owner) = c.name("owner") {
            known.insert(format!("{}/{}", owner.as_str(), &c["repo"]));
        }
    }
    let references = |note: &Note, refs: &str| -> Vec<_> {
        ONE_REF
            .captures_iter(refs)
            .map(|c| (c[0].to_string(), candidates(&c, &note.repos, &known)))
            .collect()
    };
    let waited: BTreeSet<String> = notes
        .iter()
        .flat_map(|n| on_refs(&n.text).map(move |c| (n, c)))
        .flat_map(|(n, c)| references(n, &c["refs"]))
        .flat_map(|(_, names)| names)
        .collect();
    let found = check_refs(&waited, &|name| ended(name, get));
    // A minimal page checks issue access, not just repository metadata. Reuse it for this beat.
    let mut samples = BTreeMap::new();
    let mut rules_out = |repo: &str, number: u64| {
        let sample = samples.entry(repo.to_string()).or_insert_with(|| {
            let text = get(&format!("repos/{repo}/issues?state=all&per_page=1"))?;
            serde_json::from_str::<Vec<Value>>(&text).map_err(|e| e.to_string())
        });
        sample
            .as_ref()
            .map(|items| {
                items
                    .iter()
                    .all(|issue| issue["number"].as_u64().is_some_and(|n| n != number))
            })
            .map_err(Clone::clone)
    };

    let mut past = Vec::new();
    for note in &notes {
        let mut says = |what: String, at: Option<u64>| {
            past.push(Past {
                place: note.place.clone(),
                what,
                ago: at.map(|at| ago(now_ms.saturating_sub(at))),
            });
        };
        let ends = |at: Option<&regex::Match<'_>>| at.map_or(0, regex::Match::end);
        // The wait that decides whether the line is dropped, by where its words end.
        let drop = note.file.as_ref().and(DROP_WHEN.captures(&note.text));
        let drop_at = drop
            .as_ref()
            .map(|c| ends(c.name("refs").or(c.name("day")).as_ref()));
        let asks = DROPS.find(&note.text).map(|m| m.start());
        let says_when = |c: &regex::Captures<'_>| {
            asks.is_some_and(|at| c.get(0).is_some_and(|wait| wait.start() >= at))
        };
        let (mut done, mut waits) = (None, false);
        for c in on_refs(&note.text) {
            let (words, refs) = (&c[0], &c["refs"]);
            waits |= says_when(&c);
            let mut last: Option<u64> = Some(0);
            let mut how = Vec::new();
            for (raw, names) in references(note, refs) {
                let full = if raw.starts_with('#') {
                    match bare_number(&names, &found, &mut rules_out) {
                        Ok(full) => full,
                        Err(_) => {
                            last = None;
                            continue;
                        }
                    }
                } else {
                    names.first()
                };
                let Some(full) = full else {
                    says(
                        format!(
                            "waits on {raw}, which doesn't say whose repository; write it as owner/repo#12"
                        ),
                        None,
                    );
                    last = None;
                    continue;
                };
                match &found[full] {
                    // Retry a named reference next beat, but never count a failure as a match.
                    Err(why) if passing(why) => last = None,
                    Err(why) => {
                        says(format!("waits on {full}, which can't be read: {why}"), None);
                        last = None;
                    }
                    Ok(None) => last = None,
                    Ok(Some((end, at))) => {
                        last = last.map(|l| l.max(*at));
                        how.push(format!("{full} {end}"));
                    }
                }
            }
            let Some(at) = last else { continue };
            let done_well = how
                .iter()
                .all(|h| !h.contains(" without ") && !h.contains(" as "));
            let how = how.join(", ");
            if done_well && drop_at == Some(ends(c.name("refs").as_ref())) {
                done = Some(how);
            } else {
                says(format!("\"{words}\", but {how}"), Some(at));
            }
        }
        for c in ON_DAY.captures_iter(&note.text).filter(|_| note.dated) {
            waits |= says_when(&c);
            let Ok(day) = parse_iso8601_utc_ms(&format!("{}T00:00:00Z", &c["day"])) else {
                continue;
            };
            // A day has begun everywhere on Earth 12 hours after it does in UTC, and ended 36.
            let hours = if c.name("from").is_some() { 12 } else { 36 };
            if now_ms < day + hours * HOUR_MS {
                continue;
            }
            if drop_at == Some(ends(c.name("day").as_ref())) {
                done = Some(format!("{} is over", &c["day"]));
            } else {
                says(format!("\"{}\", which has passed", &c[0]), None);
            }
        }
        if let (Some(why), Some(file)) = (done, &note.file) {
            if let Err(e) = drop_line(root, file, &note.text, &why, now_ms) {
                says(
                    format!("{why}, but the line couldn't be dropped: {e}"),
                    None,
                );
            }
        } else if note.file.is_some() && !waits && asks.is_some() {
            says("says to drop it, but names nothing I can check; write \"Drop this line once owner/repo#12 merges.\" or \"Drop this line after 2027-01-04.\"".into(), None);
        }
    }
    past.dedup();
    past
}

/// Deletes `line` from `file` as it reads now, and says so in the diary.
fn drop_line(root: &Path, file: &Path, line: &str, why: &str, now_ms: u64) -> std::io::Result<()> {
    let text = std::fs::read_to_string(file)?;
    let mut left: Vec<&str> = text.split('\n').collect();
    if let Some(at) = left.iter().position(|l| l.trim_end_matches('\r') == line) {
        left.remove(at);
        let mut new = tempfile::NamedTempFile::new_in(file.parent().unwrap_or(root))?;
        std::io::Write::write_all(&mut new, left.join("\n").as_bytes())?;
        new.as_file()
            .set_permissions(std::fs::metadata(file)?.permissions())?;
        new.persist(file)?;
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let said = format!(
            "- {} dropped a line from psyche/{name} as it asked, since {why}: {line}",
            format_iso8601_utc(now_ms)
        );
        // The line is in the bundle's git history too.
        let _ = DeskRecord::new(root).append(DeskKind::Diary, &day_from_ms(now_ms), &said);
    }
    Ok(())
}

/// Whether GitHub may well answer the next time it is asked.
pub(crate) fn passing(why: &str) -> bool {
    ["no answer in", "error connecting", "HTTP 5", "rate limit"]
        .iter()
        .any(|passing| why.contains(passing))
        || exhausted_files(why)
}

fn exhausted_files(why: &str) -> bool {
    why.contains("Too many open files")
        || (cfg!(unix)
            && ["(os error 24)", "(os error 23)"]
                .iter()
                .any(|error| why.contains(error)))
}

/// Read through the `gh` this machine is signed in to.
pub(crate) fn on_github(path: &str) -> Result<String, String> {
    let mut gh = std::process::Command::new("gh");
    gh.env("PATH", ouro_core::exec::tool_path())
        .args(["api", path]);
    super::git::run_until(
        gh,
        None,
        // 20 s: this lane's agent 12-22, a stuck request must not hold up the beat; a guess
        Duration::from_secs(20),
        &AtomicBool::new(false),
    )
}

pub(super) fn check_refs<'a>(
    waited: &'a BTreeSet<String>,
    lookup: &(dyn Fn(&str) -> Ended + Sync),
) -> BTreeMap<&'a String, Ended> {
    std::thread::scope(|s| {
        let asked: Vec<_> = waited.iter().map(|r| (r, s.spawn(|| lookup(r)))).collect();
        let answer = |t: std::thread::ScopedJoinHandle<'_, Ended>| {
            t.join().unwrap_or_else(|_| Err("the check failed".into()))
        };
        asked.into_iter().map(|(r, t)| (r, answer(t))).collect()
    })
}

pub(crate) fn ended(full: &str, get: impl Fn(&str) -> Result<String, String>) -> Ended {
    let (repo, number) = full.split_once('#').ok_or("missing issue number")?;
    let said = get(&format!("repos/{repo}/issues/{number}"))?;
    let issue: Value = serde_json::from_str(&said).map_err(|e| e.to_string())?;
    if issue["number"].as_u64() != Some(number.parse::<u64>().map_err(|e| e.to_string())?) {
        return Err("GitHub didn't return the requested number".into());
    }
    match issue["state"].as_str() {
        Some("open") => return Ok(None),
        Some("closed") => (),
        _ => return Err("GitHub didn't return an issue state".into()),
    }
    let merged = &issue["pull_request"]["merged_at"];
    let (how, at) = if merged.is_string() {
        ("merged", merged)
    } else if issue["pull_request"].is_object() {
        ("closed without merging", &issue["closed_at"])
    } else if issue["state_reason"] == "not_planned" {
        ("closed as not planned", &issue["closed_at"])
    } else {
        ("closed", &issue["closed_at"])
    };
    let at = at.as_str().ok_or("GitHub didn't return a closing time")?;
    let at = parse_iso8601_utc_ms(at).map_err(|e| e.to_string())?;
    Ok(Some((how.to_string(), at)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    /// 2026-12-22T12:00:00Z.
    const NOW: u64 = 1_797_940_800_000;

    fn github(path: &str) -> Result<String, String> {
        let issue = match path {
            "repos/a/tool/issues/1" => serde_json::json!({
                "number": 1, "state": "closed", "pull_request": {"merged_at": "2026-12-22T09:00:00Z"}
            }),
            "repos/a/tool/issues/2" => serde_json::json!({"number": 2, "state": "open"}),
            "repos/a/tool/issues/3" => serde_json::json!({
                "number": 3, "state": "closed", "pull_request": {}, "closed_at": "2026-12-22T10:00:00Z"
            }),
            "repos/a/tool/issues/5" => serde_json::json!({
                "number": 5, "state": "closed", "state_reason": "not_planned", "closed_at": "2026-12-22T11:00:00Z"
            }),
            "repos/b/gone/issues/4" => return Err("no b/gone#4".into()),
            other => return Err(format!("no {other}")),
        };
        Ok(issue.to_string())
    }

    fn agent(tacit: &str, cards: &[(&str, &str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("psyche")).unwrap();
        fs::write(dir.path().join("psyche/TACIT.md"), tacit).unwrap();
        for (slug, status, next) in cards {
            let card = dir.path().join("desk/work").join(slug);
            fs::create_dir_all(&card).unwrap();
            let text = format!(
                "---\nstatus: {status}\nrepos:\n  - name: tool\n    url: 'https://github.com/a/tool.git'\n---\n**Next step:** {next}\n- 2026-12-01: until #1 merged we waited\n"
            );
            fs::write(card.join("task.md"), text).unwrap();
        }
        dir
    }

    fn read(dir: &tempfile::TempDir) -> Vec<String> {
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let past = past(&arc, dir.path(), NOW, &github);
        past.iter().map(Past::to_string).collect()
    }

    #[test]
    fn only_a_wait_for_the_reference_itself_asks_github() {
        let dir = agent(
            "",
            &[
                ("direct", "processing", "once #1 merges"),
                ("until", "processing", "until #1"),
                ("undo", "processing", "once the revert of #1"),
                (
                    "report",
                    "processing",
                    "once a report from a build with #3 arrives",
                ),
                ("test", "processing", "when tests on a/tool#5 finish"),
                (
                    "link",
                    "processing",
                    "once [a/tool#1](https://github.com/a/tool/pull/1) merges",
                ),
            ],
        );
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let calls = std::sync::Mutex::new(Vec::new());
        let past = past(&arc, dir.path(), NOW, &|path| {
            calls.lock().unwrap().push(path.to_string());
            github(path)
        });
        assert_eq!(calls.into_inner().unwrap(), ["repos/a/tool/issues/1"]);
        assert_eq!(
            past.iter().map(Past::to_string).collect::<Vec<_>>(),
            [
                "card work/direct: \"once #1\", but a/tool#1 merged 3h ago",
                "card work/link: \"once [a/tool#1\", but a/tool#1 merged 3h ago",
                "card work/undo: \"once the revert of #1\", but a/tool#1 merged 3h ago",
                "card work/until: \"until #1\", but a/tool#1 merged 3h ago",
            ]
        );
    }

    #[test]
    fn a_merge_settles_only_a_wait_for_the_merge() {
        for over in [
            "When PRs #1 and a/tool#1 merge",
            "once both #1 and a/tool#1 merge",
            "once #1's merged",
            "until #1’s merge",
            "once **#1** merges, check the build is live",
            "when my PR #1 lands",
        ] {
            assert_eq!(on_refs(over).count(), 1, "{over}");
        }
        for more in [
            "When #1's app tests finish",
            "when #1 tests finish",
            "When a/tool#1 is released, point",
            "once #1 is merged and released",
            "once #1 merges and is live",
            "When [a/tool#1](https://github.com/a/tool/pull/1) is released",
            "once a release with #1 is out",
        ] {
            assert_eq!(on_refs(more).count(), 0, "{more}");
        }
    }

    #[test]
    fn a_bare_number_on_a_card_with_one_repository_is_that_ones_even_when_github_fails() {
        let dir = agent("", &[("go", "processing", "When #1 merges")]);
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let says = |why: &str| {
            let past = past(&arc, dir.path(), NOW, &|_| Err(why.to_string()));
            past.iter().map(Past::to_string).collect::<Vec<_>>()
        };
        assert!(says("gh: no answer in 20 s").is_empty());
        assert_eq!(
            says("gh: Not Found (HTTP 404)"),
            ["card work/go: waits on a/tool#1, which can't be read: gh: Not Found (HTTP 404)"]
        );
    }

    #[test]
    fn exhausted_files_retry_the_reference_without_settling_or_dropping_its_note() {
        let dir = agent(
            "- Wait. Drop this line once a/tool#1 merges.\n",
            &[("go", "processing", "When #1 merges")],
        );
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for why in [
            "gh: Too many open files (os error 24)",
            "gh: Too many open files in system (os error 23)",
        ] {
            assert!(past(&arc, dir.path(), NOW, &|_| Err(why.into())).is_empty());
            assert!(
                fs::read_to_string(dir.path().join("psyche/TACIT.md"))
                    .unwrap()
                    .contains("Drop this line")
            );
        }
        for why in [
            "gh: No such file or directory (os error 2)",
            "gh: Permission denied (os error 13)",
            "gh: Not Found (HTTP 404)",
            "gh: Bad credentials (HTTP 401)",
        ] {
            let findings = past(&arc, dir.path(), NOW, &|_| Err(why.into()));
            assert!(findings.iter().any(|p| p.what.contains(why)), "{why}");
        }
        assert!(!past(&arc, dir.path(), NOW, &github).is_empty());
        assert!(
            !fs::read_to_string(dir.path().join("psyche/TACIT.md"))
                .unwrap()
                .contains("Drop this line")
        );
    }

    #[test]
    fn file_error_numbers_are_interpreted_on_the_platform_that_reported_them() {
        assert_eq!(passing("gh: resource failed (os error 24)"), cfg!(unix));
        assert_eq!(passing("gh: resource failed (os error 23)"), cfg!(unix));
        assert!(!passing("gh: Permission denied (os error 13)"));
        assert!(!passing("gh: invalid resource (os error 240)"));
    }

    #[test]
    fn a_bare_number_needs_one_match_and_proof_the_other_repositories_are_readable() {
        let dir = agent("", &[]);
        let card = dir.path().join("desk/work/merge");
        fs::create_dir_all(&card).unwrap();
        fs::write(
            card.join("task.md"),
            "---\nstatus: processing\nrepos:\n  - name: a/tool\n  - name: a/docs\n  - name: a/other\n---\n**Next step:** When #1 merges\n",
        )
        .unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let missing = Err("gh: Not Found (HTTP 404)");
        let check = |tool: bool, issue: Result<&str, &str>, list: Result<&str, &str>| {
            let get = |path: &str| {
                match path {
                    "repos/a/tool/issues/1" if !tool => missing,
                    "repos/a/tool/issues?state=all&per_page=1" => Ok("[]"),
                    "repos/a/docs/issues/1" => missing,
                    "repos/a/docs/issues?state=all&per_page=1" => Ok(r#"[{"number":9}]"#),
                    "repos/a/other/issues/1" => issue,
                    "repos/a/other/issues?state=all&per_page=1" => list,
                    _ => return github(path),
                }
                .map(str::to_owned)
                .map_err(str::to_owned)
            };
            past(&arc, dir.path(), NOW, &get)
                .iter()
                .map(Past::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            check(true, missing, Ok("[]")),
            ["card work/merge: \"When #1\", but a/tool#1 merged 3h ago"]
        );
        for (tool, issue, list) in [
            (true, Ok(r#"{"number":1,"state":"open"}"#), Ok("[]")),
            (true, missing, missing),
            (true, missing, Err("gh: Forbidden (HTTP 403)")),
            (true, missing, Ok("{}")),
            (true, missing, Ok(r#"[{"number":1}]"#)),
            (true, Err("gh: Forbidden (HTTP 403)"), Ok("[]")),
            (true, Err("gh: no answer in 20 s"), Ok("[]")),
            (true, Err("gh: rate limit exceeded"), Ok("[]")),
            (true, Err("gh: Bad Gateway (HTTP 502)"), Ok("[]")),
            (true, Ok("bad response"), Ok("[]")),
            (false, missing, Ok("[]")),
            (false, Err("gh: no answer in 20 s"), Ok("[]")),
            (false, Ok(r#"{"number":2,"state":"open"}"#), Ok("[]")),
            (false, Ok(r#"{"number":1}"#), Ok("[]")),
            (false, Ok(r#"{"number":1,"state":"closed"}"#), Ok("[]")),
        ] {
            assert_eq!(
                check(tool, issue, list),
                [
                    "card work/merge: waits on #1, which doesn't say whose repository; write it as owner/repo#12"
                ],
                "tool: {tool}, issue: {issue:?}, list: {list:?}"
            );
        }
    }

    #[test]
    fn file_exhaustion_defers_candidate_and_access_checks_but_not_known_ambiguity() {
        let dir = agent("", &[]);
        let card = dir.path().join("desk/work/merge");
        fs::create_dir_all(&card).unwrap();
        fs::write(
            card.join("task.md"),
            "---\nstatus: processing\nrepos:\n  - name: a/tool\n  - name: a/docs\n---\n**Next step:** When #1 and a/tool#2 merge\n",
        ).unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for access in [false, true] {
            let found = past(&arc, dir.path(), NOW, &|path| match path {
                "repos/a/docs/issues/1" if access => Err("gh: Not Found (HTTP 404)".into()),
                "repos/a/docs/issues/1" | "repos/a/docs/issues?state=all&per_page=1" => {
                    Err("gh: Too many open files (os error 24)".into())
                }
                "repos/a/tool/issues/2" => Err("gh: Bad credentials (HTTP 401)".into()),
                _ => github(path),
            });
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].what.contains("Bad credentials"), "{found:?}");
        }
        fs::write(
            card.join("task.md"),
            "---\nstatus: processing\nrepos:\n  - name: a/tool\n  - name: a/docs\n---\n**Next step:** When #1 merges\n",
        ).unwrap();
        let recovered = past(&arc, dir.path(), NOW, &|path| match path {
            "repos/a/docs/issues/1" => Err("gh: Not Found (HTTP 404)".into()),
            "repos/a/docs/issues?state=all&per_page=1" => Ok("[]".into()),
            _ => github(path),
        });
        assert!(
            recovered.iter().any(|p| p.what.contains("a/tool#1 merged")),
            "{recovered:?}"
        );
        let ambiguous = past(&arc, dir.path(), NOW, &|path| match path {
            "repos/a/docs/issues/1" => Ok(r#"{"number":1,"state":"open"}"#.into()),
            _ => github(path),
        });
        assert!(
            ambiguous
                .iter()
                .any(|p| p.what.contains("doesn't say whose repository")),
            "{ambiguous:?}"
        );
    }

    #[test]
    fn a_line_that_says_when_to_drop_it_is_dropped_then_and_the_diary_keeps_it() {
        let dir = agent(
            "# T\n- Old way. Drop this line once a/tool#1 merges.\n- Soon. Drop this line once a/tool#2 merges.\n- Never. Drop this line once a/tool#3 merges.\n- Away. Drop this line after 2026-12-20.\n- Back. Drop this line after 2026-12-30.\n- Vague. Drop this line once it merges.\n- Both. Drop this line once a/tool#1 merges and a/tool#2 merges.\n- Undo. Drop this line once the revert of a/tool#1 merges.\n- Keep. Do not delete this line when a/tool#1 merges.\n- Plan. Drop this line when a/tool#5 closes.\n- Today. Drop this line after 2026-12-22.\n",
            &[],
        );
        assert_eq!(
            read(&dir),
            [
                "psyche/TACIT.md:4: \"once a/tool#3\", but a/tool#3 closed without merging 2h ago",
                "psyche/TACIT.md:7: says to drop it, but names nothing I can check; write \"Drop this line once owner/repo#12 merges.\" or \"Drop this line after 2027-01-04.\"",
                "psyche/TACIT.md:8: \"once a/tool#1\", but a/tool#1 merged 3h ago",
                "psyche/TACIT.md:9: \"once the revert of a/tool#1\", but a/tool#1 merged 3h ago",
                "psyche/TACIT.md:10: \"when a/tool#1\", but a/tool#1 merged 3h ago",
                "psyche/TACIT.md:11: \"when a/tool#5\", but a/tool#5 closed as not planned 1h ago",
            ]
        );
        let left = fs::read_to_string(dir.path().join("psyche/TACIT.md")).unwrap();
        assert!(
            !left.contains("Old way") && !left.contains("Away"),
            "{left}"
        );
        assert!(
            left.starts_with("# T\n- Soon.")
                && left.ends_with("- Today. Drop this line after 2026-12-22.\n"),
            "{left}"
        );
        let diary = dir.path().join("desk/_record/diary/2026-12-22.md");
        let diary = fs::read_to_string(diary).unwrap();
        assert!(
            diary.contains("since a/tool#1 merged: - Old way."),
            "{diary}"
        );
        assert!(
            diary.contains("since 2026-12-20 is over: - Away."),
            "{diary}"
        );
    }

    #[test]
    fn a_wait_that_is_over_is_told_by_date_link_or_the_name_only_one_repository_has() {
        let dir = agent(
            "Until tool#1 lands, wait.\nUntil https://github.com/a/tool/pull/1 lands, wait.\nuntil a/tool#1 and a/tool#2 land\nuntil 2026-12-20\nuntil 2026-12-22\nnot before Pat is back on 2026-12-22\nnot before 2026-12-23\nuntil #9 ships\nonce b/gone#4 merges\nRestarts once turns finish (a/tool#1). Until then, no.\n",
            &[],
        );
        assert_eq!(
            read(&dir),
            [
                "psyche/TACIT.md:1: \"Until tool#1\", but a/tool#1 merged 3h ago",
                "psyche/TACIT.md:2: \"Until https://github.com/a/tool/pull/1\", but a/tool#1 merged 3h ago",
                "psyche/TACIT.md:4: \"until 2026-12-20\", which has passed",
                "psyche/TACIT.md:6: \"not before Pat is back on 2026-12-22\", which has passed",
                "psyche/TACIT.md:8: waits on #9, which doesn't say whose repository; write it as owner/repo#12",
                "psyche/TACIT.md:9: waits on b/gone#4, which can't be read: no b/gone#4",
            ]
        );
    }

    #[test]
    fn a_live_cards_next_step_and_an_open_promise_are_read_too() {
        let dir = agent(
            "",
            &[
                ("go", "processing", "When #1 merges: install it."),
                ("wait", "processing", "When #1 and #2 merge: install both."),
                ("held", "paused", "When #1 merges: install it."),
                ("over", "done", "When #1 merges: install it."),
            ],
        );
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, status) in [("p1", "pending"), ("p2", "kept")] {
            let body = serde_json::json!({"content": "Tell Pat by 2026-12-20 once a/tool#1 merges", "status": status});
            arc.put_record(PROMISE_KINDS[0], id, &body).unwrap();
        }
        assert_eq!(
            read(&dir),
            [
                "card work/go: \"When #1\", but a/tool#1 merged 3h ago",
                "promise [p1]: \"once a/tool#1\", but a/tool#1 merged 3h ago",
            ]
        );
    }
}
