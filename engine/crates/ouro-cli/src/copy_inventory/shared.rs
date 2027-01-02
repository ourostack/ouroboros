//! Start records: what a copy leaves on the bundle's git remote so doctor can name it from any
//! other machine, with no shared key and whatever state its sync is in.
//!
//! Each copy writes only `refs/ouro/starts/<machine>/<copy>`, from a small repository of its own
//! under `~/.ouro-cli/copies`, so a stuck merge in the bundle can't hold it up. A record isn't
//! encrypted: it goes only where the bundle itself is pushed, and holds six facts. It is only
//! shown. Nothing waits for it, and it never counts as cover, decides who answers or grants
//! anything. When it can't be written the copy says so and carries on.

use super::{Line, Start, directory, file, format_iso8601_utc, previous};
use ouro_core::turn::{local_host_id, local_machine_id, read_local_machine_name};
use ouro_daemon::heart::copies;
use ouro_daemon::heart::git::{address, git_in, reason, run_until};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const STARTS: &str = "refs/ouro/starts/";
const GONE: &str = "refs/ouro/gone/";
/// How often a running copy says on the remote that it is still there. This is for finding a copy
/// forgotten for days, so it needn't cost a push a minute.
pub(super) const EVERY_MS: u64 = 15 * 60_000;
/// Three missed records in a row.
const SILENT_MS: u64 = 3 * EVERY_MS;
/// For everything one try takes, its turn included. In the background, as for the copies' notes.
pub(super) const PATIENT: Duration = Duration::from_secs(20);
/// While someone waits for the answer of `down` or `doctor`.
pub(super) const BRIEF: Duration = Duration::from_secs(8);
/// While a daemon ends, which a restart may be waiting for.
pub(super) const PARTING: Duration = Duration::from_secs(4);

type Result<T> = std::result::Result<T, String>;

/// Everything that leaves the machine. Never a path, a process, an error or anyone's words.
#[derive(Serialize, Deserialize, PartialEq)]
struct Observation {
    machine: String,
    name: String,
    build: String,
    started_ms: u64,
    last_seen_ms: u64,
    stopped: bool,
}

/// Somebody's word, from another machine, that the copy last seen in one observation is gone.
#[derive(Serialize, Deserialize)]
struct Gone {
    by: String,
    name: String,
    at_ms: u64,
}

/// One part of a ref's name.
fn part(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['.', '-'])
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

/// Text doctor can print on one line as it is.
fn plain(value: &str) -> bool {
    !value.trim().is_empty() && !value.contains(|c: char| c.is_control() || c == '`')
}

fn time(ms: u64) -> bool {
    ms > 0 && i64::try_from(ms).is_ok_and(|ms| jiff::Timestamp::from_millisecond(ms).is_ok())
}

impl Observation {
    fn valid(&self) -> bool {
        part(&self.machine)
            && plain(&self.name)
            && plain(&self.build)
            && time(self.started_ms)
            && time(self.last_seen_ms)
    }
}

struct Board {
    bundle: PathBuf,
    repo: PathBuf,
    remote: String,
    until: Instant,
    /// Ends what is under way.
    ending: Arc<AtomicBool>,
    /// Held for as long as the board is open, so what one process of this copy writes never
    /// overtakes another's.
    _held: File,
}

impl Board {
    fn open(
        bundle: &Path,
        remote: String,
        limit: Duration,
        ending: Arc<AtomicBool>,
    ) -> Result<Self> {
        let until = Instant::now() + limit;
        if remote.starts_with('-') || remote.contains([':', '/']) {
            return Err(
                "`sync.remote` in agent.json must be the name of a git remote, such as `origin`"
                    .into(),
            );
        }
        let io = |e: std::io::Error| format!("can't keep start records on this machine: {e}");
        std::fs::create_dir_all(directory().map_err(io)?).map_err(io)?;
        let repo = file(bundle).map_err(io)?.with_extension("git");
        let held = File::create(repo.with_extension("lock")).map_err(io)?;
        loop {
            match held.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(e)) => return Err(io(e)),
                Err(TryLockError::WouldBlock) => {}
            }
            if Instant::now() >= until || ending.load(Ordering::SeqCst) {
                return Err("another process of this copy is still at it".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let board = Self {
            bundle: bundle.into(),
            repo,
            remote,
            until,
            ending,
            _held: held,
        };
        if !board.repo.join("HEAD").exists() {
            board.git(&["init", "-q", "--bare"], None)?;
        }
        Ok(board)
    }

    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    fn git(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        // In the bundle's folder with its settings: they say how to reach and sign in to its
        // remote, whose address may be relative to it.
        let mut c = git_in(&self.bundle);
        let config = self.bundle.join(".git/config");
        c.arg("-c")
            .arg(format!("include.path={}", config.display()));
        c.args(["-c", "core.bare=true"]);
        c.arg(format!("--git-dir={}", self.repo.display()));
        c.args(args);
        c.env("LC_ALL", "C");
        // Nobody is there to answer ssh, which would ask on the terminal and wait.
        if std::env::var_os("SSH_ASKPASS").is_none() {
            c.env("SSH_ASKPASS", "false")
                .env("SSH_ASKPASS_REQUIRE", "force");
        }
        run_until(c, input, self.left(), &self.ending)
            .map(|s| s.trim().to_string())
            .map_err(|why| reason(&why))
    }

    /// Takes in what every copy last said. Offline, what was read before still stands.
    fn fetch(&self) -> Result<()> {
        let refs = [STARTS, GONE].map(|r| format!("+{r}*:{r}*"));
        self.git(
            &[
                "fetch",
                "-q",
                "--prune",
                "--no-tags",
                // Else a bundle that is a partial clone has git keep every record for good.
                "--no-filter",
                "--no-write-fetch-head",
                &self.remote,
                &refs[0],
                &refs[1],
            ],
            None,
        )
        .map(drop)
    }

    /// Puts `value` in this machine's own `reference` on the remote.
    fn put(&self, reference: &str, value: &impl Serialize) -> Result<()> {
        let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let agent = self.bundle.file_stem().unwrap_or_default();
        let in_bundle = |args: &[&str]| {
            let mut c = git_in(&self.bundle);
            c.args(args);
            run_until(c, None, self.left(), &self.ending)
        };
        let taken = format!("--remotes={}", self.remote);
        let email = address(in_bundle, &agent.to_string_lossy(), || {
            in_bundle(&["rev-list", "-1", &taken])
        })?
        .email;
        let tree = self.git(&["mktree"], Some(""))?;
        let commit = self.git(
            &[
                "-c",
                "user.name=ouro",
                "-c",
                &format!("user.email={email}"),
                "commit-tree",
                &tree,
                "-F",
                "-",
            ],
            Some(&text),
        )?;
        let to = format!("+{commit}:{reference}");
        self.git(&["push", "-q", &self.remote, &to], None)?;
        // Only now: this ref says what the remote has.
        self.git(&["update-ref", reference, &commit], None)?;
        // The records that newer ones replaced.
        let _ = self.git(&["prune", "--expire=now"], None);
        Ok(())
    }

    /// Each record under `prefix`: the rest of its ref's name, its commit and its text.
    fn records(&self, prefix: &str) -> Result<Vec<(String, String, String)>> {
        let format = "--format=%(refname) %(objectname) %(contents:subject)";
        let said = self.git(&["for-each-ref", format, prefix], None)?;
        Ok(said
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ' ');
                let key = parts.next()?.strip_prefix(prefix)?;
                let commit = parts.next()?;
                Some((
                    key.into(),
                    commit.into(),
                    parts.next().unwrap_or_default().into(),
                ))
            })
            .collect())
    }

    /// Every copy's record as last read, and whether one of them couldn't be understood.
    fn starts(&self) -> Result<(Vec<Seen>, bool)> {
        let gone = self.records(GONE)?;
        let mut unreadable = false;
        let mut seen = Vec::new();
        for (key, observation, text) in self.records(STARTS)? {
            let row = serde_json::from_str::<Observation>(&text).ok();
            let row = row.filter(|r| r.valid());
            let Some((row, copy)) = row.zip(key.split_once('/')).and_then(|(row, (m, copy))| {
                (m == row.machine && part(copy)).then(|| (row, copy.to_string()))
            }) else {
                unreadable = true;
                continue;
            };
            let gone = gone.iter().find_map(|(key, _, text)| {
                let (about, by) = key.split_once('/')?;
                let word: Gone = serde_json::from_str(text).ok()?;
                (about == observation
                    && by == word.by
                    && by != row.machine
                    && plain(&word.name)
                    && time(word.at_ms))
                .then_some(word)
            });
            seen.push(Seen {
                copy,
                observation,
                row,
                gone,
            });
        }
        Ok((seen, unreadable))
    }
}

struct Seen {
    copy: String,
    observation: String,
    row: Observation,
    gone: Option<Gone>,
}

/// Whether this copy leaves start records: one whose agent keeps `sync` off doesn't.
pub(super) fn shares(start: &Start) -> bool {
    !start.copy_id.is_empty() && crate::sync::remote(&start.bundle).is_some()
}

/// Puts what this machine knows of the copy in `bundle` on the remote, unless the remote has it
/// already. It reads the copy's local record once it is its turn, so a slow process never says
/// something older than what is there.
pub(super) fn publish(bundle: &Path, limit: Duration, ending: Arc<AtomicBool>) -> Result<()> {
    let known = || previous(bundle).map_err(|e| e.to_string());
    let Some(start) = known()? else {
        return Ok(());
    };
    if start.copy_id.is_empty() {
        return Ok(());
    }
    let Some(remote) = crate::sync::remote(bundle) else {
        let shared = file(bundle).is_ok_and(|f| f.with_extension("git").exists());
        return if shared && !bundle.exists() {
            Err("its folder is gone, and with it the way to its git remote".into())
        } else {
            Ok(())
        };
    };
    let board = Board::open(bundle, remote, limit, ending)?;
    let Some(start) = known()? else {
        return Ok(());
    };
    let row = Observation {
        machine: start
            .machine
            .ok_or("this machine has no id to record it under")?,
        name: start.name,
        build: start.build,
        started_ms: start.started_ms,
        last_seen_ms: start.stopped_ms.unwrap_or(start.last_seen_ms),
        stopped: start.stopped_ms.is_some(),
    };
    if !row.valid() || !part(&start.copy_id) {
        return Err("this machine's name or id can't be used in a record".into());
    }
    let reference = format!("{STARTS}{}/{}", row.machine, start.copy_id);
    let there = board.records(&reference)?;
    if there
        .iter()
        .any(|(_, _, text)| serde_json::from_str(text).is_ok_and(|old: Observation| old == row))
    {
        return Ok(());
    }
    board.put(&reference, &row)
}

pub(super) fn add(data: &mut Value, bundle: &Path, now: u64) {
    let Some(remote) = crate::sync::remote(bundle) else {
        return;
    };
    let read = Board::open(bundle, remote, BRIEF, Arc::default()).and_then(|board| {
        let fetched = board.fetch();
        // What is here already takes no time to read, however long the remote took.
        let board = Board {
            until: Instant::now() + BRIEF,
            ..board
        };
        Ok((board.starts()?, board.records(GONE)?, fetched))
    });
    let ((seen, unreadable), gone, fetched) = match read {
        Ok(read) => read,
        Err(why) => {
            data["starts_error"] = json!(format!("can't read the copies' start records: {why}"));
            return;
        }
    };
    if let Err(why) = fetched {
        data["starts_error"] = json!(format!(
            "can't fetch the copies' start records, so this shows the last ones read: {why}"
        ));
    } else if unreadable {
        data["starts_error"] = json!(
            "a start record on the bundle's git remote can't be read, so a copy may be missing here"
        );
    }
    let mut all = Vec::new();
    for one in seen {
        let here = data["local_copies"].as_array().into_iter().flatten();
        if here
            .into_iter()
            .any(|c| c["machine"] == one.row.machine && c["copy_id"] == one.copy)
        {
            continue;
        }
        let mut item = json!(one.row);
        item["observation"] = json!(one.observation);
        item["silent"] = json!(now.saturating_sub(one.row.last_seen_ms) >= SILENT_MS);
        if let Some(gone) = one.gone {
            item["reported_gone"] = json!(gone);
        }
        all.push(item);
    }
    data["copy_starts"] = json!(all);
    let gone = gone
        .iter()
        .filter_map(|(key, _, _)| Some(key.split_once('/')?.0));
    data["reported_gone"] = json!(gone.collect::<Vec<_>>());
}

pub(crate) fn confirm_gone(bundle: &Path, observation: &str, now: u64) -> Result<()> {
    let bundle = &bundle.canonicalize().map_err(|e| e.to_string())?;
    let remote = crate::sync::remote(bundle)
        .ok_or("`sync` is off in agent.json, so there are no start records")?;
    let board = Board::open(bundle, remote, PATIENT, Arc::default())?;
    // What it said last decides, so not from memory.
    board.fetch()?;
    let (seen, _) = board.starts()?;
    let by = local_machine_id().map_err(|e| format!("this machine has no id: {e}"))?;
    let start = seen.iter().find(|one| one.observation == observation);
    let (machine, last_seen_ms) = if let Some(one) = start {
        if one.row.stopped {
            return Err("that copy already said it stopped".into());
        }
        (one.row.machine.clone(), one.row.last_seen_ms)
    } else {
        // A copy on a build from before start records has only its note.
        let (copies, silent) = copies::doctor_report(bundle, now);
        copies
            .as_array()
            .into_iter()
            .flatten()
            .chain(&silent)
            .filter(|c| c["here"] != true && c["stopped"] != true)
            .find(|c| note_id(c).as_deref() == Some(observation))
            .and_then(|c| Some((c["machine"].as_str()?.into(), c["last_seen_ms"].as_u64()?)))
            .ok_or(
                "no copy was last heard from in that record; it may have been heard from since",
            )?
    };
    if machine == by || now.saturating_sub(last_seen_ms) < SILENT_MS {
        return Err("only a copy on another machine that hasn't been heard from for 45 minutes can be reported gone".into());
    }
    let word = Gone {
        by,
        name: read_local_machine_name().unwrap_or_else(|| local_host_id().into()),
        at_ms: now,
    };
    board.put(&format!("{GONE}{observation}/{}", word.by), &word)
}

/// What `--confirm-gone` takes for a copy known only by its note: whose, and when it went out.
pub(crate) fn note_id(copy: &Value) -> Option<String> {
    let machine = copy["machine"].as_str().filter(|m| part(m))?;
    Some(format!("{machine}-{}", copy["last_seen_ms"].as_u64()?))
}

/// Whether a quiet copy's note adds nothing to what the start records say of its machine: they
/// name it, or it was stopped or reported gone since that note.
pub(crate) fn told_of(data: &Value, copy: &Value) -> bool {
    let gone = data["reported_gone"].as_array().into_iter().flatten();
    if note_id(copy).is_some_and(|id| gone.into_iter().any(|g| *g == id)) {
        return true;
    }
    let seen = copy["last_seen_ms"].as_u64().unwrap_or(u64::MAX);
    let starts = data["copy_starts"].as_array().into_iter().flatten();
    let mut here = starts
        .filter(|s| copy["machine"].is_string() && s["machine"] == copy["machine"])
        .map(|s| match &s["reported_gone"]["at_ms"] {
            Value::Null if s["stopped"] == true => s["last_seen_ms"].as_u64(),
            Value::Null => Some(u64::MAX),
            at => at.as_u64(),
        });
    here.any(|closed| closed >= Some(seen))
}

/// What was last said of another copy that shows no life in its notes.
#[derive(Debug, PartialEq)]
pub(crate) enum Last {
    Stopped,
    /// Somebody said its machine is gone for good.
    Gone,
    /// Nothing says it stopped, so it may be running.
    Unheard,
}

/// The last word on `copy`, from its note or the start records of its machine, whichever is newer.
/// A restarted copy can have an old note that says it stopped, and one that crashed before `down`
/// has a note that doesn't.
pub(crate) fn last_word(data: &Value, copy: &Value) -> Last {
    let gone = data["reported_gone"].as_array().into_iter().flatten();
    if note_id(copy).is_some_and(|id| gone.into_iter().any(|g| *g == id)) {
        return Last::Gone;
    }
    let seen = copy["last_seen_ms"].as_u64();
    let starts: Vec<_> = data["copy_starts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| copy["machine"].is_string() && s["machine"] == copy["machine"])
        .collect();
    // A record is up to 15 minutes old while its copy runs, so an open one need not be newer than
    // a note that says stopped: another copy on that machine may have written it.
    let open = starts.iter().any(|s| {
        s["stopped"] != true
            && s["reported_gone"].is_null()
            && (copy["stopped"] != true || s["silent"] != true || s["last_seen_ms"].as_u64() > seen)
    });
    if open {
        return Last::Unheard;
    }
    let closed = starts
        .iter()
        .filter_map(|s| match s["reported_gone"]["at_ms"].as_u64() {
            Some(at) => Some((at, Last::Gone)),
            None => Some((s["last_seen_ms"].as_u64()?, Last::Stopped)),
        });
    match closed
        .filter(|(at, _)| Some(*at) >= seen)
        .max_by_key(|(at, _)| *at)
    {
        Some((_, last)) => last,
        None if copy["stopped"] == true => Last::Stopped,
        None => Last::Unheard,
    }
}

/// Whether another copy's last note is no older than its start record may be before that counts as
/// silent. A daemon on a busy machine or behind a slow remote can be this late.
pub(crate) fn only_late(copy: &Value) -> bool {
    copy["stopped"] != true
        && copy["unreadable"] != true
        && copy["seen_s_ago"]
            .as_u64()
            .is_some_and(|ago| ago < SILENT_MS / 1000)
}

/// Whether a copy on `row`'s machine shares notes, if only late.
fn shares_notes(data: &Value, row: &Value) -> bool {
    let mut notes = data["copies"].as_array().into_iter().flatten();
    notes.any(|c| {
        (c["alive"] == true || only_late(c))
            && c["unreadable"] != true
            && c["machine"] == row["machine"]
    })
}

/// The start records doctor names: every copy not known to have stopped, but for one whose notes
/// already speak for it. A machine has one note however many copies run there.
fn named(data: &Value) -> Vec<&Value> {
    let open: Vec<_> = data["copy_starts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["stopped"] != true && row["reported_gone"].is_null())
        .collect();
    let covered = |row: &Value| {
        row["silent"] != true
            && shares_notes(data, row)
            && open
                .iter()
                .filter(|o| o["machine"] == row["machine"])
                .count()
                == 1
    };
    open.iter().copied().filter(|row| !covered(row)).collect()
}

pub(super) fn lines(data: &Value, lines: &mut Vec<Line>) {
    if let Some(why) = data["starts_error"].as_str() {
        lines.push(Line {
            unread: true,
            ..Line::green("starts", why)
        });
    }
    for row in named(data) {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let date = |key: &str| format_iso8601_utc(row[key].as_u64().unwrap_or_default());
        let mut says = format!(
            "{} ({}), {}, started {}, last heard from {}",
            text("name"),
            text("machine"),
            text("build"),
            date("started_ms"),
            date("last_seen_ms")
        );
        says.push_str(if row["silent"] == true {
            "; not confirmed stopped"
        } else if shares_notes(data, row) {
            "; one copy on that machine shares notes, and this may not be the one"
        } else {
            "; it shares no notes, so while it runs it may answer twice or miss what others did"
        });
        says.push_str(". To stop it, run `ouro-v2 doctor` on that machine: it prints the `ouro-v2 down --bundle <path>` to use");
        if row["silent"] == true {
            says.push_str(&format!(
                ". If that machine is gone for good: `ouro-v2 down --confirm-gone {}`",
                text("observation")
            ));
        }
        lines.push(Line {
            unread: true,
            ..Line::green("copy start", says)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_from_before_the_stop_or_the_report_is_not_named_again() {
        let copy = json!({"machine": "machine_shed", "last_seen_ms": 5_000, "alive": false});
        let with = |start: Value, gone: Value| {
            told_of(
                &json!({"copy_starts": [start], "reported_gone": gone}),
                &copy,
            )
        };
        let start = |stopped: bool, seen: u64, gone: Value| json!({"machine": "machine_shed", "last_seen_ms": seen, "stopped": stopped, "reported_gone": gone});
        assert!(
            with(start(false, 4_000, Value::Null), json!([])),
            "its start names it"
        );
        assert!(with(start(true, 6_000, Value::Null), json!([])));
        assert!(
            !with(start(true, 4_000, Value::Null), json!([])),
            "it wrote a note since"
        );
        assert!(with(
            start(false, 4_000, json!({"at_ms": 9_000})),
            json!([])
        ));
        assert!(!with(json!({"machine": "machine_other"}), json!([])));
        // Known only by its note.
        assert!(with(json!({}), json!(["machine_shed-5000"])));
        assert!(
            !with(json!({}), json!(["machine_shed-4000"])),
            "it was heard from later"
        );
    }

    #[test]
    fn a_copy_is_named_unless_its_own_notes_show_it_alive() {
        let start =
            json!({"machine": "machine_b", "name": "b.local", "silent": false, "stopped": false});
        let note = json!([{"machine": "machine_b", "alive": true}]);
        let said = |starts: Value, notes: &Value| {
            let mut lines = Vec::new();
            super::lines(&json!({"copy_starts": starts, "copies": notes}), &mut lines);
            lines.into_iter().map(|l| l.says).collect::<Vec<_>>()
        };
        assert!(said(json!([start]), &note).is_empty());
        assert!(said(json!([start]), &json!([]))[0].contains("it shares no notes"));
        // One note can't speak for two copies.
        let two = said(json!([start, start]), &note);
        assert_eq!(two.len(), 2);
        assert!(two[0].contains("may not be the one"));
    }
}
