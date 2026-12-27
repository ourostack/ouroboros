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
fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}

/// A wait for one or more references, all of which must be settled.
static ON_REFS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?i)\b(?:until|once|when|not before|this line after)\b[^.;:(]{{0,60}}?(?P<refs>{REF}(?:(?:, and |, | and ){REF})*)"
    ))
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
/// A repository a card's frontmatter names.
static CARD_REPO: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?:name: ['"]?|github\.com/)([\w-]+/[\w.-]+)"#));
/// How a pull request or issue ended and when, `None` while it is open, or why it can't be told.
pub(crate) type Ended = Result<Option<(String, u64)>, String>;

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

/// The `owner/repo#12` that `raw` means, if only one can be meant: a bare number is in `here`,
/// and a repository with no owner is the one `known` holds by that name.
fn full_name(raw: &str, here: &BTreeSet<String>, known: &BTreeSet<String>) -> Option<String> {
    let c = ONE_REF.captures(raw)?;
    let (repo, n) = (&c["repo"], &c["n"]);
    if let Some(owner) = c.name("owner") {
        return Some(format!("{}/{repo}#{n}", owner.as_str()));
    }
    let named = |full: &&String| {
        full.split_once('/')
            .is_some_and(|(_, r)| r.eq_ignore_ascii_case(repo))
    };
    let mut meant: Vec<&String> = if repo.is_empty() {
        here.iter().collect()
    } else {
        known.iter().filter(named).collect()
    };
    let only = meant.pop().filter(|_| meant.is_empty())?;
    Some(format!("{only}#{n}"))
}

/// The notes past what they waited for, as of `now_ms`, once the lines that said to drop them
/// are gone. `ended` answers for each `owner/repo#12`.
pub(crate) fn past(
    arc: &ArcStore,
    root: &Path,
    now_ms: u64,
    ended: &(dyn Fn(&str) -> Ended + Sync),
) -> Vec<Past> {
    let notes = notes(arc, root);
    let mut known: BTreeSet<String> = notes.iter().flat_map(|n| n.repos.clone()).collect();
    for c in notes.iter().flat_map(|n| ONE_REF.captures_iter(&n.text)) {
        if let Some(owner) = c.name("owner") {
            known.insert(format!("{}/{}", owner.as_str(), &c["repo"]));
        }
    }
    let full = |note: &Note, refs: &str| -> Vec<(String, Option<String>)> {
        let refs = ONE_REF.find_iter(refs).map(|m| m.as_str().to_string());
        refs.map(|raw| (raw.clone(), full_name(&raw, &note.repos, &known)))
            .collect()
    };
    let waited: BTreeSet<String> = notes
        .iter()
        .flat_map(|n| ON_REFS.captures_iter(&n.text).map(move |c| (n, c)))
        .flat_map(|(n, c)| full(n, &c["refs"]))
        .filter_map(|(_, full)| full)
        .collect();
    let found = check_refs(&waited, ended);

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
        for c in ON_REFS.captures_iter(&note.text) {
            let (words, refs) = (&c[0], &c["refs"]);
            waits |= says_when(&c);
            let mut last: Option<u64> = Some(0);
            let mut how = Vec::new();
            for (raw, full) in full(note, refs) {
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
                match &found[full.as_str()] {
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

pub(super) fn check_refs<'a>(
    waited: &'a BTreeSet<String>,
    ended: &(dyn Fn(&str) -> Ended + Sync),
) -> BTreeMap<&'a str, Ended> {
    std::thread::scope(|s| {
        let asked: Vec<_> = waited
            .iter()
            .map(|r| (r.as_str(), s.spawn(|| ended(r))))
            .collect();
        let answer = |t: std::thread::ScopedJoinHandle<'_, Ended>| {
            t.join().unwrap_or_else(|_| Err("the check failed".into()))
        };
        asked.into_iter().map(|(r, t)| (r, answer(t))).collect()
    })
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

/// What GitHub says of `owner/repo#12`, through the `gh` this machine is signed in to.
pub(crate) fn on_github(full: &str) -> Ended {
    let path = full.replacen('#', "/issues/", 1);
    let mut gh = std::process::Command::new("gh");
    gh.env("PATH", ouro_core::exec::tool_path())
        .args(["api", &format!("repos/{path}")]);
    let said = super::git::run_until(
        gh,
        None,
        // 20 s: this lane's agent 12-22, a stuck request must not hold up the beat; a guess
        Duration::from_secs(20),
        &AtomicBool::new(false),
    );
    let said = match said {
        // GitHub's trouble passes: the next beat asks again.
        Err(why)
            if ["no answer in", "error connecting", "HTTP 5", "rate limit"]
                .iter()
                .any(|passing| why.contains(passing)) =>
        {
            return Ok(None);
        }
        said => said?,
    };
    let issue: Value = serde_json::from_str(&said).map_err(|e| e.to_string())?;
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
    let at = at.as_str().and_then(|at| parse_iso8601_utc_ms(at).ok());
    Ok(at.map(|at| (how.to_string(), at)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    /// 2026-12-22T12:00:00Z.
    const NOW: u64 = 1_797_940_800_000;

    fn github(full: &str) -> Ended {
        match full {
            "a/tool#1" => Ok(Some(("merged".into(), NOW - 3 * HOUR_MS))),
            "a/tool#2" => Ok(None),
            "a/tool#3" => Ok(Some(("closed without merging".into(), NOW - 2 * HOUR_MS))),
            "a/tool#5" => Ok(Some(("closed as not planned".into(), NOW - HOUR_MS))),
            other => Err(format!("no {other}")),
        }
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
