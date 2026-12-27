//! A start is a small, untrusted observation, not a note. Only the inventory reads these
//! refs. In particular, neither a start nor a statement that a machine is gone can vote on
//! work, suppress a reply or count as cover. No network transport is enabled here.

use super::{Line, Start, format_iso8601_utc};
use ouro_daemon::heart::copies::SILENT;
use ouro_daemon::heart::git::{git_in, run_until};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const STARTS: &str = "refs/ouro/starts/";
const GONE: &str = "refs/ouro/gone/";
const UNAVAILABLE: &str =
    "can't reach the private local bare bundle remote; the copy may only be visible here";
const UNREADABLE: &str = "some start records could not be verified; the list may be incomplete";
const NOT_SHARED: &str =
    "start records require a private local bare bundle remote; no machine details were sent";
// #3913, 2026-12-27: a conservative page for six short identity/time fields, not
// arbitrary files referenced by an untrusted ref. Apply the same limit in both directions.
const MAX_RECORD: usize = 4096;

type Result<T> = std::result::Result<T, &'static str>;

// A distinct wire type, not a filtered local record: never include a path, PID, git author,
// agent name, operational errors or the contents of a note.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    machine: String,
    name: String,
    build: String,
    started_ms: u64,
    last_seen_ms: u64,
    stopped: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Gone {
    by: String,
    at_ms: u64,
    observation: String,
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.".contains(c))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Observation {
    fn valid(&self) -> bool {
        label(&self.machine)
            && label(&self.name)
            && self.build.starts_with("ouro-v2 ")
            && self
                .build
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " ._+-()".contains(c))
            && self.started_ms > 0
            && self.started_ms <= self.last_seen_ms
            && i64::try_from(self.last_seen_ms)
                .ok()
                .is_some_and(|ms| jiff::Timestamp::from_millisecond(ms).is_ok())
    }
}

fn git(dir: &Path, args: &[&str], input: Option<&str>) -> Result<String> {
    let mut cmd = git_in(dir);
    cmd.args(["--no-lazy-fetch", "--no-replace-objects"])
        .args(args);
    run_until(cmd, input, crate::SOON, &AtomicBool::new(false))
        .map(|s| s.trim_end().to_owned())
        .map_err(|_| UNAVAILABLE)
}

/// Only a previously configured, owner-private bare directory. Never treat a git URL,
/// network write access, a push-only override or an arbitrary working tree as permission.
#[cfg(unix)]
fn private(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(home) = crate::user_home_dir().and_then(|h| h.metadata().ok()) else {
        return false;
    };
    dir.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == home.uid() && m.mode() & 0o077 == 0)
}

#[cfg(not(unix))]
fn private(_: &Path) -> bool {
    false
}

struct Board(PathBuf);

impl Board {
    fn open(root: &Path, name: &str) -> Result<Self> {
        if !label(name) || name.starts_with('-') || !root.join(".git/config").is_file() {
            return Err(UNAVAILABLE);
        }
        let url = git(root, &["remote", "get-url", "--all", name], None)?;
        let path = PathBuf::from(&url);
        if !path.is_absolute()
            || url.contains(['\n', '\r'])
            || url.starts_with("//")
            || git(root, &["remote", "get-url", "--push", "--all", name], None)? != url
        {
            return Err(NOT_SHARED);
        }
        Ok(Self(path))
    }

    fn check(&self) -> Result<()> {
        if !private(&self.0) || self.run(&["rev-parse", "--is-bare-repository"], None)? != "true" {
            return Err(NOT_SHARED);
        }
        Ok(())
    }

    fn run(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let mut command = vec!["--git-dir=."];
        command.extend_from_slice(args);
        git(&self.0, &command, input)
    }

    fn put(&self, reference: &str, value: &impl Serialize, previous: &str) -> Result<()> {
        let text = serde_json::to_string(value).map_err(|_| UNREADABLE)?;
        if text.len() > MAX_RECORD {
            return Err("start record too large; no machine details were sent");
        }
        let oid = self.run(&["hash-object", "-w", "--stdin"], Some(&text))?;
        // An old process finishing a stop must not replace a later start.
        self.run(
            &["update-ref", "--no-deref", reference, &oid, previous],
            None,
        )?;
        Ok(())
    }

    fn read<T: serde::de::DeserializeOwned>(&self, oid: &str) -> Result<T> {
        if !valid_id(oid) {
            return Err(UNREADABLE);
        }
        let size = self.run(&["cat-file", "-s", oid], None)?;
        if !matches!(size.parse::<usize>(), Ok(1..=MAX_RECORD)) {
            return Err(UNREADABLE);
        }
        serde_json::from_str(&self.run(&["cat-file", "blob", oid], None)?).map_err(|_| UNREADABLE)
    }

    fn publish(&self, start: &Start, stopped: Option<u64>) -> Result<()> {
        self.check()?;
        let observation = Observation {
            machine: start
                .machine
                .clone()
                .ok_or("no machine id for the start record")?,
            name: start.name.clone(),
            build: start.build.clone(),
            started_ms: start.started_ms,
            last_seen_ms: stopped.unwrap_or(start.last_seen_ms),
            stopped: stopped.is_some(),
        };
        if !observation.valid() || !valid_id(&start.copy_id) {
            return Err("invalid machine label or build; no start record written");
        }
        let reference = format!("{STARTS}{}/{}", observation.machine, start.copy_id);
        let before = self.run(
            &["for-each-ref", "--format=%(objectname)", &reference],
            None,
        )?;
        if !before.is_empty() {
            let old: Observation = self.read(&before)?;
            if old.machine != observation.machine
                || old.started_ms > observation.started_ms
                || (old.started_ms == observation.started_ms
                    && (old.stopped || old.last_seen_ms > observation.last_seen_ms))
            {
                return Err("this start has been superseded; its record was not changed");
            }
        }
        self.put(&reference, &observation, &before)
    }
}

pub(super) fn publish(start: &Start, stopped: Option<u64>) -> Result<()> {
    if start.test_copy {
        return Ok(());
    }
    let Some(remote) = crate::sync::remote(&start.bundle) else {
        return Ok(());
    };
    Board::open(&start.bundle, &remote)?.publish(start, stopped)
}

#[derive(Default, Serialize, Deserialize)]
struct Seen {
    starts: BTreeMap<String, (String, Observation)>,
    gone: BTreeMap<String, Gone>,
}

impl Seen {
    fn update(&mut self, board: &Board) -> Result<()> {
        board.check()?;
        let refs = board.run(
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                STARTS,
                GONE,
            ],
            None,
        )?;
        let mut invalid = false;
        for line in refs.lines() {
            let Some((reference, oid)) = line.split_once(' ') else {
                continue;
            };
            if let Some(key) = reference.strip_prefix(STARTS)
                && let Some((machine, id)) = key.split_once('/')
                && valid_id(id)
                && let Ok(row) = board.read::<Observation>(oid)
                && machine == row.machine
                && row.valid()
            {
                let old = self
                    .starts
                    .get(key)
                    .map(|(_, r)| (r.started_ms, r.last_seen_ms, r.stopped));
                if old.is_none_or(|prior| prior <= (row.started_ms, row.last_seen_ms, row.stopped))
                {
                    self.starts.insert(key.into(), (oid.into(), row));
                }
            } else if let Some(key) = reference.strip_prefix(GONE)
                && let Some((target, by)) = key.split_once('/')
                && valid_id(target)
                && label(by)
                && let Ok(row) = board.read::<Gone>(oid)
                && row.observation == target
                && row.by == by
            {
                self.gone.insert(target.into(), row);
            } else {
                invalid = true;
            }
        }
        if invalid { Err(UNREADABLE) } else { Ok(()) }
    }
}

pub(super) fn add(data: &mut Value, root: &Path, now: u64) {
    let Some(remote) = crate::sync::remote(root) else {
        return;
    };
    let board = match Board::open(root, &remote) {
        Ok(board) => board,
        Err(why) => {
            data["starts_error"] = json!(why);
            return;
        }
    };
    let Some(cache) = super::directory().ok().map(|dir| {
        let key = Sha256::digest(board.0.as_os_str().as_encoded_bytes());
        dir.join(format!("{key:x}.seen"))
    }) else {
        data["starts_error"] = json!(UNREADABLE);
        return;
    };
    let mut seen: Seen = match std::fs::read(&cache) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            data["starts_error"] = json!(UNREADABLE);
            Seen::default()
        }),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                data["starts_error"] = json!(UNREADABLE);
            }
            Seen::default()
        }
    };
    if let Err(why) = seen.update(&board) {
        data["starts_error"] = json!(why);
    }
    if !seen.starts.is_empty()
        && (data["starts_error"].is_null() || data["starts_error"] == UNREADABLE)
        && super::directory()
            .and_then(std::fs::create_dir_all)
            .and_then(|()| super::write(cache, &seen))
            .is_err()
    {
        data["starts_error"] = json!("couldn't keep the last start records locally");
    }
    let mut all = Vec::new();
    for (key, (oid, row)) in &seen.starts {
        let own = data["local_copies"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| {
                c["machine"] == row.machine
                    && key
                        .split_once('/')
                        .is_some_and(|(_, id)| c["copy_id"] == id)
            });
        if !row.valid() || !valid_id(oid) || own {
            continue;
        }
        let mut item = json!(row);
        item["observation"] = json!(oid);
        item["silent"] = json!(now.saturating_sub(row.last_seen_ms) >= SILENT);
        if let Some(gone) = seen.gone.get(oid)
            && label(&gone.by)
            && gone.by != row.machine
            && gone.observation == *oid
            && gone.at_ms.saturating_sub(row.last_seen_ms) >= SILENT
            && gone.at_ms <= now
        {
            item["reported_gone"] = json!(gone);
        }
        all.push(item);
    }
    data["copy_starts"] = json!(all);
}

pub(crate) fn confirm_gone(root: &Path, oid: &str, now: u64) -> Result<()> {
    let remote = crate::sync::remote(root).ok_or(UNAVAILABLE)?;
    let board = Board::open(root, &remote)?;
    let mut seen = Seen::default();
    seen.update(&board)?;
    let by = ouro_core::turn::local_machine_id().map_err(|_| "no machine id for this report")?;
    let Some((_, row)) = seen.starts.values().find(|(id, _)| id == oid) else {
        return Err("no current start matches that observation");
    };
    if !label(&by)
        || row.machine == by
        || row.stopped
        || now.saturating_sub(row.last_seen_ms) < SILENT
    {
        return Err("only a silent copy on another machine can be reported gone");
    }
    let mark = Gone {
        by,
        at_ms: now,
        observation: oid.into(),
    };
    board.put(&format!("{GONE}{oid}/{}", mark.by), &mark, "")
}

pub(super) fn lines(data: &Value, lines: &mut Vec<Line>) {
    if let Some(why) = data["starts_error"].as_str() {
        lines.push(Line {
            unread: true,
            ..Line::green("starts", why)
        });
    }
    for row in data["copy_starts"].as_array().into_iter().flatten() {
        if row["stopped"] == true || row["reported_gone"].is_object() {
            continue;
        }
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let date = |key: &str| format_iso8601_utc(row[key].as_u64().unwrap_or_default());
        let mut says = format!(
            "{} ({}), {}, started {}, last heard from {}. Start record only, not proof of cover. To stop it, run `ouro-v2 doctor` there and use the bundle path it names with `ouro-v2 down --bundle <path>` there",
            text("name"),
            text("machine"),
            text("build"),
            date("started_ms"),
            date("last_seen_ms")
        );
        if row["silent"] == true {
            says.push_str(&format!(
                ". If you verified it is gone: `ouro-v2 down --confirm-gone {}`",
                text("observation")
            ));
        }
        lines.push(Line {
            unread: true,
            ..Line::green("copy start", says)
        });
    }
}
