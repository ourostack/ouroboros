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
use ouro_daemon::heart::git::{address, git_in, run_until};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const STARTS: &str = "refs/ouro/starts/";
const GONE: &str = "refs/ouro/gone/";
/// How often a running copy says on the remote that it is still there. This is for finding a copy
/// forgotten for days, so it needn't cost a push a minute.
pub(super) const EVERY_MS: u64 = 15 * 60_000;
/// Three missed records in a row.
const SILENT_MS: u64 = 3 * EVERY_MS;
/// For one git command in the background, as for the copies' notes.
pub(super) const PATIENT: Duration = Duration::from_secs(20);
/// While someone waits for the answer of `down` or `doctor`.
pub(super) const BRIEF: Duration = Duration::from_secs(8);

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

/// The line of git's answer that says what went wrong, without a sign-in from the address.
fn reason(said: &str) -> String {
    let said = said.strip_prefix("git: ").unwrap_or(said);
    let line = said.lines().map(str::trim).find(|l| !l.is_empty());
    crate::sync::safe_problem(line.unwrap_or("git gave no reason"))
        .trim_end_matches('.')
        .to_string()
}

struct Board {
    bundle: PathBuf,
    repo: PathBuf,
    remote: String,
    limit: Duration,
    /// Held for as long as the board is open, so what one process of this copy writes never
    /// overtakes another's.
    _held: File,
}

impl Board {
    fn open(bundle: &Path, remote: String, limit: Duration) -> Result<Self> {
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
        held.lock().map_err(io)?;
        let board = Self {
            bundle: bundle.into(),
            repo,
            remote,
            limit,
            _held: held,
        };
        if !board.repo.join("HEAD").exists() {
            board.git(&["init", "-q", "--bare"], None)?;
        }
        Ok(board)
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
        run_until(c, input, self.limit, &AtomicBool::new(false))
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
            run_until(c, None, self.limit, &AtomicBool::new(false))
        };
        let taken = format!("--remotes={}", self.remote);
        let email = address(in_bundle, &agent.to_string_lossy(), &taken);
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

/// Whether this copy leaves start records: a test copy never does, nor does one whose agent
/// keeps `sync` off.
pub(super) fn shares(start: &Start) -> bool {
    !start.test_copy && !start.copy_id.is_empty() && crate::sync::remote(&start.bundle).is_some()
}

/// Puts what this machine knows of the copy in `bundle` on the remote, unless the remote has it
/// already. It reads the copy's local record once it is its turn, so a slow process never says
/// something older than what is there.
pub(super) fn publish(bundle: &Path, limit: Duration) -> Result<()> {
    let known = || previous(bundle).map_err(|e| e.to_string());
    let Some(start) = known()? else {
        return Ok(());
    };
    if start.test_copy || start.copy_id.is_empty() {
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
    let board = Board::open(bundle, remote, limit)?;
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
    let read = Board::open(bundle, remote, BRIEF).and_then(|board| {
        let fetched = board.fetch();
        board.starts().map(|read| (read, fetched))
    });
    let ((seen, unreadable), fetched) = match read {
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
}

pub(crate) fn confirm_gone(bundle: &Path, observation: &str, now: u64) -> Result<()> {
    let bundle = &bundle.canonicalize().map_err(|e| e.to_string())?;
    let remote = crate::sync::remote(bundle)
        .ok_or("`sync` is off in agent.json, so there are no start records")?;
    let board = Board::open(bundle, remote, PATIENT)?;
    // What it said last decides, so not from memory.
    board.fetch()?;
    let (seen, _) = board.starts()?;
    let by = local_machine_id().map_err(|e| format!("this machine has no id: {e}"))?;
    let Some(one) = seen.iter().find(|one| one.observation == observation) else {
        return Err("no copy's last start record is that one; it may have been heard from".into());
    };
    if one.row.stopped {
        return Err("that copy already said it stopped".into());
    }
    if one.row.machine == by || now.saturating_sub(one.row.last_seen_ms) < SILENT_MS {
        return Err("only a silent copy on another machine can be reported gone".into());
    }
    let word = Gone {
        by,
        name: read_local_machine_name().unwrap_or_else(|| local_host_id().into()),
        at_ms: now,
    };
    board.put(&format!("{GONE}{observation}/{}", word.by), &word)
}

/// The start records doctor names: every copy not known to have stopped, but for one whose notes
/// already show it alive. A machine has one note however many copies run there.
pub(crate) fn named(data: &Value) -> Vec<&Value> {
    let open: Vec<_> = data["copy_starts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["stopped"] != true && row["reported_gone"].is_null())
        .collect();
    let covered = |row: &Value| {
        let notes = data["copies"].as_array().into_iter().flatten();
        let mut alive = notes.filter(|c| c["alive"] == true && c["unreadable"] != true);
        row["silent"] != true
            && alive.any(|c| c["machine"] == row["machine"])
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
        } else {
            "; it is running and shares no notes, so it may answer twice or miss what others did"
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
