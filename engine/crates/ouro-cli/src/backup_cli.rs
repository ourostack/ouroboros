//! `ouro-v2 backup`, `backup list` and `backup verify`: copies of the agent's database to restore
//! from, the copies kept, and whether one is intact.
//!
//! - `backup` asks the live daemon for one (`POST /v1/backup`) when a daemon is up, and makes it
//!   in this process otherwise, the same way: `VACUUM INTO` a new file in `state/backups/`,
//!   checked with `PRAGMA integrity_check`, flushed, hashed (SHA-256) and renamed into place,
//!   then the oldest removed so the newest `--keep` remain. `--out` writes one copy where you say
//!   and removes nothing.
//! - `backup list` lists `state/backups/`, newest first.
//! - `backup verify` checks one file without changing it or writing beside it: SQLite's
//!   integrity check, its SHA-256 and the records in each of the agent's core tables. It needs no
//!   bundle, so a copy can be checked anywhere, before it is restored.

use crate::ax::{
    AxRef, OutcomeBuilder, OutcomeState, Postcondition, TOOL_NAME, error_line, next_step,
};
use crate::memory_cli::shell_word;
use crate::{
    ControlClient, ExecResult, Parsed, Reached, Usage, absolute, arg, failure, flag,
    resolve_bundle_dir,
};
use ouro_arc::{
    ArcError, ArcStore, BACKUPS_DIR, BackupReceipt, DEFAULT_BACKUP_KEEP, DEFAULT_QUERY_MAX_BYTES,
    OnlineBackupReceipt, QueryOptions, bundle_db_path, format_iso8601_utc, parse_iso8601_utc_ms,
    query_readonly_sql, utc_from_ms,
};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::{BackupError, Daemon};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The agent's core tables, whose records `backup verify` counts, each with one record's name.
const CORE_TABLES: [(&str, &str); 5] = [
    ("episodes", "episode"),
    ("obligations", "obligation"),
    ("cares", "care"),
    ("intentions", "intention"),
    ("habits", "habit"),
];
/// Most problems `backup verify` reads from `PRAGMA integrity_check`.
const MAX_PROBLEMS: usize = 20;
/// How every SQLite database file begins.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
/// Bytes in a SQLite database header.
const HEADER_LEN: usize = 100;
/// How `state/backups/` names a backup: `ouro-<UTC time>Z.db`.
const NAME_PREFIX: &str = "ouro-";
const NAME_SUFFIX: &str = "Z.db";

/// A backup as `POST /v1/backup` describes it, and as this process makes one.
#[derive(Deserialize)]
struct Receipt {
    path: PathBuf,
    bytes: u64,
    sha256: String,
    integrity_ok: bool,
    created_at_ms: u64,
    /// How many backups `state/backups/` keeps; none for a backup written to `--out`.
    #[serde(default)]
    keep: Option<usize>,
    #[serde(default)]
    pruned: Vec<PathBuf>,
    #[serde(default)]
    prune_errors: Vec<String>,
}

impl Receipt {
    fn written(backup: BackupReceipt) -> Self {
        Self {
            path: backup.path,
            bytes: backup.bytes,
            sha256: backup.sha256,
            integrity_ok: backup.integrity_ok,
            created_at_ms: backup.created_at_ms,
            keep: None,
            pruned: Vec::new(),
            prune_errors: Vec::new(),
        }
    }

    fn kept(online: OnlineBackupReceipt) -> Self {
        Self {
            keep: Some(online.keep),
            pruned: online.pruned,
            prune_errors: online.prune_errors,
            ..Self::written(online.backup)
        }
    }
}

/// Who made a backup: the live daemon at its address, or this process.
enum Via<'a> {
    Daemon(&'a str),
    Here,
    /// Here, because the daemon runs and didn't answer.
    Silent,
}

/// `ouro-v2 backup [--out <path>] [--keep <N>]`.
pub(crate) fn backup(p: &Parsed, daemon: &Daemon, agent: &str) -> Result<ExecResult, Usage> {
    let root = daemon.bundle().root();
    let scope = bundle_scope(p, root);
    // The parser has already held --keep to its range.
    let keep: Option<usize> = flag(p, "keep").and_then(|raw| raw.parse().ok());
    let db = bundle_db_path(root);
    let now_ms = daemon.clock().now_ms();

    if let Some(out) = flag(p, "out") {
        if let Some(keep) = keep {
            return Err(Usage {
                thing: "--keep".into(),
                problem: "--keep sets how many backups state/backups/ keeps, and --out writes one backup elsewhere without removing any".into(),
                fix: format!(
                    "drop --keep to write `{out}`, or drop --out to back up into state/backups/ and keep the newest {keep}"
                ),
                valid: vec!["--out <path>".into(), "--keep <N>".into()],
            });
        }
        if !db.is_file() {
            return Ok(nothing_to_back_up(agent));
        }
        let dest = destination(Path::new(out), now_ms);
        let folder = absolute(&dest)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let made = open_store(&db, &scope).and_then(|store| {
            store
                .backup_to_at(&dest, now_ms)
                .map_err(|e| backup_failure(&e, &folder))
        });
        return Ok(match made {
            Ok(backup) => backed_up(root, agent, Receipt::written(backup), &Via::Here),
            Err(failed) => reply(*failed, String::new()),
        });
    }

    let reached = Reached::look(root, ControlClient::DEFAULT_READ_TIMEOUT);
    let here = if matches!(reached, Reached::Silent(..)) {
        Via::Silent
    } else {
        Via::Here
    };
    if let Reached::Live(descriptor, client) = reached {
        return Ok(backup_from_daemon(
            root,
            agent,
            &scope,
            &descriptor.addr,
            &client,
            keep,
            now_ms,
        ));
    }

    if !db.is_file() {
        return Ok(nothing_to_back_up(agent));
    }
    let folder = backups_dir(root);
    let made = open_store(&db, &scope).and_then(|store| {
        store
            .online_backup_at(keep.unwrap_or(DEFAULT_BACKUP_KEEP), now_ms)
            .map_err(|e| backup_failure(&e, &folder))
    });
    Ok(match made {
        Ok(online) => backed_up(root, agent, Receipt::kept(online), &here),
        Err(failed) => reply(*failed, String::new()),
    })
}

fn backup_from_daemon(
    root: &Path,
    agent: &str,
    scope: &str,
    addr: &str,
    client: &ControlClient,
    keep: Option<usize>,
    requested_at_ms: u64,
) -> ExecResult {
    let made = client.backup(keep).and_then(|value| {
        serde_json::from_value::<Receipt>(value).map_err(|e| {
            BackupError::Unconfirmed(format!(
                "the daemon replied, but its reply is not a backup receipt ({e})"
            ))
        })
    });
    match made {
        Ok(receipt) => backed_up(root, agent, receipt, &Via::Daemon(addr)),
        Err(BackupError::Rejected(problem)) => reply(
            failure(
                "backup",
                "control_api_error",
                format!("the daemon at {addr} could not back up the database: {problem}"),
                format!(
                    "run `{TOOL_NAME} status{scope}` to check the daemon, then resolve the reported problem before retrying"
                ),
            ),
            String::new(),
        ),
        Err(BackupError::Unconfirmed(problem)) => {
            let summary = format!(
                "backup result for {agent} not confirmed: {problem}; the daemon may still be working on it"
            );
            let list = format!("{TOOL_NAME} backup list{scope} --json");
            let since = format_iso8601_utc(requested_at_ms);
            let guidance = format!(
                "this did not cancel the daemon's work; run `{list}` and look for a new file created since {since}, then run `{TOOL_NAME} backup verify <file>{scope} --json` to check it, rather than starting another backup"
            );
            let mut out = OutcomeBuilder::done("backup", &summary);
            out.state = OutcomeState::Uncertain;
            out.postcondition = Postcondition {
                checked: false,
                holds: None,
                how: "no usable backup receipt was received; the daemon's result is unknown".into(),
            };
            out.data = Some(json!({
                "via": "daemon",
                "daemon_addr": addr,
                "requested_at_ms": requested_at_ms,
                "requested_at": since,
            }));
            out.next = vec![next_step(
                list,
                "look for the completed file without requesting another backup",
            )];
            reply(out, format!("{summary}\n  {guidance}"))
        }
    }
}

/// The reply for a backup made.
fn backed_up(root: &Path, agent: &str, receipt: Receipt, via: &Via) -> ExecResult {
    let path = &receipt.path;
    let shown_path = shown(root, path);
    let integrity = if receipt.integrity_ok {
        "integrity check ok"
    } else {
        "integrity check not confirmed"
    };
    let summary = format!(
        "backed up {agent} to {shown_path}: {}, {integrity}",
        size(receipt.bytes)
    );
    let mut lines = vec![summary.clone(), format!("  sha256 {}", receipt.sha256)];
    if let Some(keep) = receipt.keep {
        let kept = if keep == 1 {
            "keeps only the newest backup".to_string()
        } else {
            format!("keeps the newest {keep} backups")
        };
        let removed = match receipt.pruned.len() {
            0 => "none removed".to_string(),
            n => format!("removed {}", count(n as u64, "older one", "older ones")),
        };
        lines.push(format!("  {kept}; {removed}"));
    }
    if let Some(first) = receipt.prune_errors.first() {
        lines.push(format!(
            "  could not remove {}: {first}",
            count(
                receipt.prune_errors.len() as u64,
                "older backup",
                "older backups"
            )
        ));
    }

    let copied = "copied state/ouro.db with VACUUM INTO, checked the copy with PRAGMA integrity_check, flushed and hashed it (SHA-256) and renamed it into place";
    let keeping = |keep: usize| count(keep as u64, "backup", "backups");
    let how = match (via, receipt.keep) {
        (Via::Daemon(addr), keep) => format!(
            "the live daemon at {addr} {copied} while it kept running, keeping the newest {}",
            keeping(keep.unwrap_or(DEFAULT_BACKUP_KEEP))
        ),
        (Via::Here, Some(keep)) => format!(
            "no daemon was running, so this process {copied}, keeping the newest {}",
            keeping(keep)
        ),
        (Via::Silent, keep) => format!(
            "the daemon was running but didn't answer, so this process {copied}, keeping the newest {}",
            keeping(keep.unwrap_or(DEFAULT_BACKUP_KEEP))
        ),
        (Via::Here, None) => {
            format!("this process {copied} at the path --out names; no backup was removed")
        }
    };
    let mut data = json!({
        "db_present": true,
        "path": path.display().to_string(),
        "bytes": receipt.bytes,
        "sha256": receipt.sha256,
        "integrity_ok": receipt.integrity_ok,
        "created_at_ms": receipt.created_at_ms,
        "created_at": format_iso8601_utc(receipt.created_at_ms),
        "keep": receipt.keep,
        "pruned": receipt.pruned.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "via": match via {
            Via::Daemon(_) => "daemon",
            Via::Here | Via::Silent => "local",
        },
    });
    if !receipt.prune_errors.is_empty() {
        data["prune_errors"] = json!(receipt.prune_errors);
    }
    if let Via::Daemon(addr) = via {
        data["daemon_addr"] = json!(addr);
    }

    let mut out = OutcomeBuilder::done("backup", &summary);
    out.target = Some(AxRef {
        kind: "backup".into(),
        id: shown_path,
        name: None,
    });
    out.findings = !receipt.integrity_ok;
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how,
    };
    out.data = Some(data);
    reply(out, lines.join("\n"))
}

/// The reply when the bundle has no database yet: nothing to copy, and nothing written.
fn nothing_to_back_up(agent: &str) -> ExecResult {
    let text = format!("nothing to back up: {agent} has no database yet (no state/ouro.db)");
    let mut out = OutcomeBuilder::done("backup", &text);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.to_string(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "found no state/ouro.db, so there is nothing to back up; nothing was written".into(),
    };
    out.data = Some(json!({"db_present": false, "path": null}));
    reply(out, text)
}

/// `state/ouro.db`, which the caller has seen is there.
fn open_store(db: &Path, scope: &str) -> Result<ArcStore, Box<OutcomeBuilder>> {
    ArcStore::open(db).map_err(|e| {
        Box::new(failure(
            "backup",
            "arc_store_error",
            format!("could not open {}: {e}", db.display()),
            format!(
                "confirm no other process holds an exclusive lock on `{}`, then retry; `{TOOL_NAME} doctor{scope}` checks the bundle",
                db.display()
            ),
        ))
    })
}

/// A backup that could not be written to `folder`.
fn backup_failure(e: &ArcError, folder: &Path) -> Box<OutcomeBuilder> {
    let fix = match e {
        ArcError::Invalid {
            what: "backup destination",
            ..
        } => format!(
            "pass --out a path that does not exist yet, or a folder to write ouro-<UTC time>.db into, e.g. `{TOOL_NAME} backup --out ~/Backups`"
        ),
        _ => format!(
            "make sure `{}` is a folder this user can write and its disk has room, then retry",
            folder.display()
        ),
    };
    Box::new(failure("backup", "backup_failed", e.to_string(), fix))
}

/// Where `--out` puts the backup: into a folder that exists as `ouro-<UTC time>.db`, otherwise
/// at the path itself. A `..` in it is resolved against the folder it names, when that exists.
fn destination(out: &Path, now_ms: u64) -> PathBuf {
    let climbs = out.components().any(|c| c == Component::ParentDir);
    if out.is_dir() {
        let dir = if climbs {
            resolved(out)
        } else {
            out.to_path_buf()
        };
        return dir.join(backup_name(now_ms));
    }
    if climbs
        && let (Some(dir), Some(name)) = (out.parent(), out.file_name())
        && dir.is_dir()
    {
        return resolved(dir).join(name);
    }
    out.to_path_buf()
}

/// `dir` with its `..` resolved as the file system resolves it, or as given when it cannot be.
fn resolved(dir: &Path) -> PathBuf {
    match fs::canonicalize(dir) {
        // Windows answers `\\?\C:\…`; people and SQLite read `C:\…`.
        Ok(path) => match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            Some(plain) if plain.as_bytes().get(1) == Some(&b':') => PathBuf::from(plain),
            _ => path,
        },
        Err(_) => dir.to_path_buf(),
    }
}

/// One file in `state/backups/`.
struct Listed {
    name: String,
    path: PathBuf,
    bytes: u64,
    created_at_ms: u64,
}

/// `ouro-v2 backup list`.
pub(crate) fn list(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let root = daemon.bundle().root();
    let scope = bundle_scope(p, root);
    let dir = backups_dir(root);
    let shown_dir = shown(root, &dir);
    let mut backups = Vec::new();
    match fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".db") {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let changed_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                backups.push(Listed {
                    created_at_ms: named_ms(&name).or(changed_ms).unwrap_or_default(),
                    name,
                    path,
                    bytes: meta.len(),
                });
            }
        }
        // No folder yet, so no backups yet. Something else in its place is not "none".
        Err(e) if e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(&dir).is_err() => {}
        Err(e) => {
            let problem = match fs::metadata(&dir) {
                Ok(meta) if !meta.is_dir() => format!("{} is a file, not a folder", dir.display()),
                _ => format!("could not read {}: {e}", dir.display()),
            };
            let out = failure(
                "backup list",
                "backups_unreadable",
                problem,
                format!(
                    "make `{}` a folder this user can read, then retry",
                    dir.display()
                ),
            );
            return reply(out, String::new());
        }
    }
    backups.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.name.cmp(&a.name))
    });

    let (summary, mut lines) = if backups.is_empty() {
        (
            format!("no backups of {agent} yet in {shown_dir}"),
            Vec::new(),
        )
    } else {
        let width = backups
            .iter()
            .map(|b| b.name.chars().count())
            .max()
            .unwrap_or(0);
        let rows = backups
            .iter()
            .map(|b| {
                format!(
                    "  {:<width$}  {}  {}",
                    b.name,
                    format_iso8601_utc(b.created_at_ms),
                    size(b.bytes)
                )
            })
            .collect();
        (
            format!(
                "{} of {agent} in {shown_dir}, newest first",
                count(backups.len() as u64, "backup", "backups")
            ),
            rows,
        )
    };
    lines.insert(0, summary.clone());

    let mut out = OutcomeBuilder::done("backup list", &summary);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.to_string(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: format!(
            "read {shown_dir} and listed each .db file in it, newest first by the UTC time in its name, or by when it last changed for a name without one"
        ),
    };
    out.data = Some(json!({
        "dir": dir.display().to_string(),
        "count": backups.len(),
        "backups": backups.iter().map(|b| json!({
            "name": b.name,
            "path": b.path.display().to_string(),
            "bytes": b.bytes,
            "created_at_ms": b.created_at_ms,
            "created_at": format_iso8601_utc(b.created_at_ms),
        })).collect::<Vec<_>>(),
    }));
    out.next = match backups.first() {
        Some(newest) => vec![next_step(
            format!(
                "{TOOL_NAME} backup verify {}{scope} --json",
                shell_word(&newest.name)
            ),
            "check that the newest backup is intact",
        )],
        None => vec![next_step(
            format!("{TOOL_NAME} backup{scope} --json"),
            "back up the agent's database now",
        )],
    };
    reply(out, lines.join("\n"))
}

/// What SQLite found in a backup.
struct Checked {
    integrity_ok: bool,
    problems: Vec<String>,
    schema_version: Option<u64>,
    /// Records in each core table it has, in [`CORE_TABLES`] order.
    counts: Option<Vec<(&'static str, &'static str, u64)>>,
}

/// `ouro-v2 backup verify <path>`. It reads no bundle unless the path is a bare file name that is
/// not there, which it then looks for in the bundle's `state/backups/`.
pub(crate) fn verify(p: &Parsed) -> Result<ExecResult, Usage> {
    let given = arg(p, "path").unwrap_or_default();
    let scope = match (flag(p, "bundle"), flag(p, "agent")) {
        (Some(bundle), _) => format!(" --bundle {}", shell_word(bundle)),
        (None, Some(agent)) => format!(" --agent {}", shell_word(agent)),
        (None, None) => String::new(),
    };
    let as_given = Path::new(given);
    let bare = matches!(
        as_given.components().collect::<Vec<_>>().as_slice(),
        [Component::Normal(_)]
    );
    // Where it also looked for a bare name that is not here: the bundle's `state/backups/`.
    let (path, shown_path, looked_in) = if fs::symlink_metadata(as_given).is_ok() || !bare {
        (as_given.to_path_buf(), given.to_string(), None)
    } else {
        let root = match resolve_bundle_dir(p) {
            Ok(root) => root,
            Err(Ok(failed)) => return Ok(reply(*failed, String::new())),
            Err(Err(usage)) => return Err(usage),
        };
        let dir = backups_dir(&root);
        let kept = dir.join(given);
        (kept.clone(), shown(&root, &kept), Some(shown(&root, &dir)))
    };
    let list_them = format!(
        "run `{TOOL_NAME} backup list{scope}` to see the backups, then verify one by name or by path"
    );

    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let problem = match &looked_in {
                Some(dir) => format!("`{given}` is not here or in {dir}"),
                None => format!("`{given}` does not exist"),
            };
            let out = failure("backup verify", "backup_not_found", problem, list_them);
            return Ok(reply(out, String::new()));
        }
        Err(e) => {
            let out = failure(
                "backup verify",
                "backup_unreadable",
                format!("could not read `{shown_path}`: {e}"),
                list_them,
            );
            return Ok(reply(out, String::new()));
        }
    };
    if !meta.is_file() {
        let out = failure(
            "backup verify",
            "backup_unreadable",
            format!("`{shown_path}` is a folder, not a backup file"),
            list_them,
        );
        return Ok(reply(out, String::new()));
    }
    let wal = sidecar(&path, "-wal");
    if wal.exists() {
        let out = failure(
            "backup verify",
            "live_database",
            format!(
                "`{shown_path}` has a write-ahead log beside it ({}), so it is a live database, or a copy of one in two files, not a backup",
                wal.display()
            ),
            format!(
                "back it up with `{TOOL_NAME} backup{scope}`, which writes one checked file, then verify that"
            ),
        );
        return Ok(reply(out, String::new()));
    }

    let (bytes, sha256, header) = match scan(&path) {
        Ok(scanned) => scanned,
        Err(e) => {
            let out = failure(
                "backup verify",
                "backup_unreadable",
                format!("could not read `{shown_path}`: {e}"),
                format!("make `{shown_path}` readable by this user, then retry"),
            );
            return Ok(reply(out, String::new()));
        }
    };
    // A write-ahead-log database opened read-only gets `-shm` and `-wal` files beside it that
    // outlive the check, so SQLite reads a private copy of it instead.
    let wal_mode = header.starts_with(SQLITE_MAGIC)
        && (header.get(18) == Some(&2) || header.get(19) == Some(&2));
    let checked = if bytes == 0 {
        not_checked("the file is empty")
    } else if !header.starts_with(SQLITE_MAGIC) {
        not_checked("it is not a SQLite database")
    } else if wal_mode {
        match rollback_copy(&path) {
            Ok((_scratch, copy)) => check(&copy),
            Err(e) => {
                let out = failure(
                    "backup verify",
                    "backup_unreadable",
                    format!("could not copy `{shown_path}` to check it privately: {e}"),
                    format!(
                        "free space in {} for a copy of it, then retry",
                        std::env::temp_dir().display()
                    ),
                );
                return Ok(reply(out, String::new()));
            }
        }
    } else {
        check(&path)
    };

    let ok = checked.problems.is_empty();
    let records = checked.counts.as_ref().map(|counts| {
        counts
            .iter()
            .map(|(_, one, n)| count(*n, one, &format!("{one}s")))
            .collect::<Vec<_>>()
            .join(", ")
    });
    let mut lines = Vec::new();
    let summary = match (ok, &records) {
        (true, Some(records)) => format!("verified {shown_path}: integrity check ok, {records}"),
        (true, None) => format!("verified {shown_path}: integrity check ok"),
        (false, _) => format!(
            "{shown_path} is not a usable backup: {}",
            checked.problems.first().map_or("", String::as_str)
        ),
    };
    lines.push(summary.clone());
    for problem in checked.problems.iter().skip(1) {
        lines.push(format!("  also: {problem}"));
    }
    if !ok && let Some(records) = &records {
        lines.push(format!("  readable records: {records}"));
    }
    let mut facts = vec![size(bytes), format!("sha256 {sha256}")];
    if let Some(version) = checked.schema_version {
        facts.push(format!("schema version {version}"));
    }
    lines.push(format!("  {}", facts.join(", ")));
    if wal_mode {
        lines.push(format!(
            "  saved in write-ahead-log mode, as a live database file is: a copy made while it was in use can miss its latest changes, which `{TOOL_NAME} backup` copies never do"
        ));
    }

    let mut out = OutcomeBuilder::done("backup verify", &summary);
    out.target = Some(AxRef {
        kind: "backup".into(),
        id: shown_path.clone(),
        name: None,
    });
    out.findings = !ok;
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: format!(
            "read `{shown_path}` without changing it or writing beside it: hashed its bytes (SHA-256), ran PRAGMA integrity_check read-only{} and counted the records in the agent's core tables",
            if wal_mode { " on a private copy" } else { "" }
        ),
    };
    out.data = Some(json!({
        "path": absolute(&path).display().to_string(),
        "bytes": bytes,
        "sha256": sha256,
        "ok": ok,
        "integrity_ok": checked.integrity_ok,
        "problems": checked.problems,
        "schema_version": checked.schema_version,
        "counts": checked.counts.as_ref().map(|counts| {
            counts
                .iter()
                .map(|(table, _, n)| ((*table).to_string(), json!(n)))
                .collect::<Map<String, Value>>()
        }),
        "wal_mode": wal_mode,
    }));
    if !ok {
        out.next = vec![next_step(
            format!("{TOOL_NAME} backup{scope} --json"),
            "make a fresh backup to keep instead of this one",
        )];
    }
    Ok(reply(out, lines.join("\n")))
}

/// A file SQLite was not asked to open, and why it is no backup.
fn not_checked(problem: &str) -> Checked {
    Checked {
        integrity_ok: false,
        problems: vec![problem.to_string()],
        schema_version: None,
        counts: None,
    }
}

/// Runs SQLite's integrity check on `db`, read-only, and counts its core tables' records.
fn check(db: &Path) -> Checked {
    let opts = QueryOptions {
        max_rows: MAX_PROBLEMS,
        max_bytes: DEFAULT_QUERY_MAX_BYTES,
    };
    let mut problems = Vec::new();
    let mut note = |problem: String| {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    };
    let integrity_ok = match query_readonly_sql(db, "SELECT * FROM pragma_integrity_check", opts) {
        Ok(result) => {
            let said: Vec<String> = result.rows.iter().filter_map(first_text).collect();
            let ok = said == ["ok"];
            if !ok {
                said.into_iter().for_each(&mut note);
                if result.truncated {
                    note("…and more that SQLite went on to list".into());
                }
            }
            ok
        }
        Err(e) => {
            note(sqlite_problem(&e));
            false
        }
    };
    let schema_version = query_readonly_sql(db, "PRAGMA user_version", opts)
        .ok()
        .and_then(|result| {
            result
                .rows
                .first()
                .and_then(|row| row["user_version"].as_u64())
        });
    let names = CORE_TABLES
        .iter()
        .map(|(table, _)| format!("'{table}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let present: Option<Vec<(&'static str, &'static str)>> = match query_readonly_sql(
        db,
        &format!("SELECT name FROM sqlite_schema WHERE type = 'table' AND name IN ({names})"),
        opts,
    ) {
        Ok(result) => {
            let found: Vec<String> = result.rows.iter().filter_map(first_text).collect();
            Some(
                CORE_TABLES
                    .into_iter()
                    .filter(|(table, _)| found.iter().any(|name| name == table))
                    .collect(),
            )
        }
        Err(e) => {
            note(sqlite_problem(&e));
            None
        }
    };
    if let Some(present) = &present {
        let missing: Vec<&str> = CORE_TABLES
            .iter()
            .map(|(table, _)| *table)
            .filter(|table| !present.iter().any(|(found, _)| found == table))
            .collect();
        if missing.len() == CORE_TABLES.len() {
            note(format!(
                "it has none of the agent's tables ({}), so it is not an ouro database",
                missing.join(", ")
            ));
        } else if !missing.is_empty() {
            note(format!(
                "it is missing the agent's {} {}",
                if missing.len() == 1 {
                    "table"
                } else {
                    "tables"
                },
                missing.join(", ")
            ));
        }
    }
    let counts = present
        .filter(|present| !present.is_empty())
        .and_then(|present| {
            let columns = present
                .iter()
                .map(|(table, _)| format!("(SELECT COUNT(*) FROM \"{table}\") AS \"{table}\""))
                .collect::<Vec<_>>()
                .join(", ");
            match query_readonly_sql(db, &format!("SELECT {columns}"), opts) {
                Ok(result) => result.rows.first().map(|row| {
                    present
                        .iter()
                        .map(|(table, one)| {
                            (*table, *one, row[*table].as_u64().unwrap_or_default())
                        })
                        .collect()
                }),
                Err(e) => {
                    note(sqlite_problem(&e));
                    None
                }
            }
        });
    Checked {
        integrity_ok,
        problems,
        schema_version,
        counts,
    }
}

/// The text in a result row's first column.
fn first_text(row: &Value) -> Option<String> {
    row.as_object()?
        .values()
        .next()?
        .as_str()
        .map(str::to_string)
}

/// What SQLite said, without the `sqlite: ` this crate's errors begin with.
fn sqlite_problem(e: &ArcError) -> String {
    match e {
        ArcError::Sqlite(inner) => inner.to_string(),
        other => other.to_string(),
    }
}

/// The file's size, its SHA-256 and its first [`HEADER_LEN`] bytes, read once.
fn scan(path: &Path) -> io::Result<(u64, String, Vec<u8>)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut header = Vec::with_capacity(HEADER_LEN);
    let mut buf = vec![0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buf[..n];
        hasher.update(chunk);
        bytes += n as u64;
        let room = HEADER_LEN.saturating_sub(header.len()).min(n);
        header.extend_from_slice(&chunk[..room]);
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((bytes, sha256, header))
}

/// A private folder, removed with everything in it when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A copy of the write-ahead-log database at `path` in a private folder, its header marked for
/// a rollback journal (bytes 18 and 19 set to 1) so SQLite opens it read-only without creating
/// a log. The file has no log of its own beside it, so it reads the same either way.
fn rollback_copy(path: &Path) -> io::Result<(Scratch, PathBuf)> {
    let dir = std::env::temp_dir().join(format!("ouro-v2-verify-{}", random_hex(&OsRng, 8)));
    create_private_dir(&dir)?;
    let scratch = Scratch(dir);
    let copy = scratch.0.join("backup.db");
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&copy)?;
    io::copy(&mut fs::File::open(path)?, &mut to)?;
    to.seek(SeekFrom::Start(18))?;
    to.write_all(&[1, 1])?;
    Ok((scratch, copy))
}

/// Makes `dir`, which must not exist yet, readable only by this user.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(dir)
}

/// Makes `dir`, which must not exist yet, in this user's own temporary folder.
#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().create(dir)
}

/// `path` with `suffix` added to its file name: `ouro.db` and `-wal` give `ouro.db-wal`.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// The bundle's `state/backups/`, beside `state/ouro.db`, where backups are kept.
pub(crate) fn backups_dir(root: &Path) -> PathBuf {
    bundle_db_path(root).with_file_name(BACKUPS_DIR)
}

/// The newest backup in `state/backups/`, by the time in its name.
pub(crate) fn newest(root: &Path) -> Option<PathBuf> {
    fs::read_dir(backups_dir(root))
        .ok()?
        .flatten()
        .filter_map(|entry| Some((named_ms(entry.file_name().to_str()?)?, entry.path())))
        .filter(|(_, path)| path.is_file())
        .max()
        .map(|(_, path)| path)
}

/// ` --bundle <path>` for the commands a reply suggests, so running one reaches the same agent;
/// empty when this command was given no agent, since they find it the same way.
fn bundle_scope(p: &Parsed, root: &Path) -> String {
    if flag(p, "bundle").is_none() && flag(p, "agent").is_none() {
        return String::new();
    }
    format!(" --bundle {}", shell_word(&root.display().to_string()))
}

/// `path` as a person reads it: inside the bundle, from the bundle's folder
/// (`state/backups/…`); elsewhere, in full.
fn shown(root: &Path, path: &Path) -> String {
    let path = absolute(path);
    [Some(root.to_path_buf()), fs::canonicalize(root).ok()]
        .into_iter()
        .flatten()
        .find_map(|r| {
            path.strip_prefix(&r)
                .ok()
                .map(|rel| rel.display().to_string())
        })
        .unwrap_or_else(|| path.display().to_string())
}

/// `ouro-<UTC time>Z.db`, the name `state/backups/` gives a backup taken at `ms`.
fn backup_name(ms: u64) -> String {
    let t = utc_from_ms(ms);
    format!(
        "{NAME_PREFIX}{:04}{:02}{:02}T{:02}{:02}{:02}.{:03}{NAME_SUFFIX}",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        ms % 1000
    )
}

/// When an `ouro-<UTC time>Z.db` name says its backup was taken.
fn named_ms(name: &str) -> Option<u64> {
    let stamp = name.strip_prefix(NAME_PREFIX)?.strip_suffix(NAME_SUFFIX)?;
    let shaped = stamp.len() == 19
        && stamp.bytes().enumerate().all(|(i, b)| match i {
            8 => b == b'T',
            15 => b == b'.',
            _ => b.is_ascii_digit(),
        });
    if !shaped {
        return None;
    }
    let iso = format!(
        "{}-{}-{}T{}:{}:{}.{}Z",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15],
        &stamp[16..19]
    );
    parse_iso8601_utc_ms(&iso).ok()
}

/// `1 backup`, `2 backups`.
fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A size as macOS shows one, in powers of 1000: `812 bytes`, `4.1 KB`, `12.5 MB`.
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return count(bytes, "byte", "bytes");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// The reply; a failure's text is its one error line.
pub(crate) fn reply(out: OutcomeBuilder, text: String) -> ExecResult {
    let text = match &out.error {
        Some(error) => error_line(TOOL_NAME, error),
        None => text,
    };
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const BACKUP_TEST_MS: u64 = 1_797_244_200_123;
    // Issue #4812 regression fixture, 2026-12-29: short client deadlines and a gated
    // loopback daemon reproduce slow copies without waiting five minutes or using live data.
    const TEST_DEADLINE: Duration = Duration::from_millis(50);

    fn slow_backup_fixture(
        test: impl FnOnce(
            &Path,
            &ControlClient,
            mpsc::Sender<()>,
            mpsc::Receiver<()>,
            thread::JoinHandle<Value>,
        ),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        fs::write(
            root.join("agent.json"),
            json!({
                "name": "keeper",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
            })
            .to_string(),
        )
        .unwrap();
        let store = ArcStore::open_bundle(&root).unwrap();
        store
            .put_record(
                "episodes",
                "one",
                &json!({"id": "one", "summary": "synthetic"}),
            )
            .unwrap();
        store.online_backup_at(7, BACKUP_TEST_MS - 60_000).unwrap();
        drop(store);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let client = ControlClient::new(format!("http://{}", server.server_addr()), "test")
            .with_turn_timeout(TEST_DEADLINE);
        let (release, gate) = mpsc::channel();
        let (accepted, seen) = mpsc::channel();
        let copy_root = root.clone();
        let worker = thread::spawn(move || {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(request.method(), &tiny_http::Method::Post);
            assert_eq!(request.url(), "/v1/backup");
            accepted.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            let store = ArcStore::open_bundle(&copy_root).unwrap();
            let receipt = store.online_backup_at(7, BACKUP_TEST_MS).unwrap();
            let value = serde_json::to_value(receipt).unwrap();
            // A caller that stopped waiting has gone away; the copy still finishes.
            let _ = request.respond(tiny_http::Response::from_string(value.to_string()));
            assert!(
                server.try_recv().unwrap().is_none(),
                "a second backup was requested"
            );
            value
        });
        test(&root, &client, release, seen, worker);
    }

    fn daemon_reply(root: &Path, client: &ControlClient) -> ExecResult {
        backup_from_daemon(
            root,
            "keeper",
            &format!(" --bundle {}", shell_word(&root.display().to_string())),
            "loopback fixture",
            client,
            None,
            BACKUP_TEST_MS,
        )
    }

    fn outcome(result: ExecResult) -> (Value, String) {
        let ExecResult::Outcome { outcome, text } = result else {
            panic!("expected an outcome")
        };
        if outcome.state == OutcomeState::Uncertain {
            assert_eq!(outcome.exit_code(), crate::EXIT_ERROR);
        }
        let value = outcome.to_json();
        assert!(crate::ax::validate_outcome(&value).is_empty(), "{value}");
        (value, text)
    }

    #[test]
    fn slow_daemon_backup_waits_past_the_turn_deadline_for_the_real_receipt() {
        slow_backup_fixture(|root, client, release, seen, worker| {
            thread::scope(|scope| {
                let (done, result) = mpsc::channel();
                scope.spawn(move || done.send(daemon_reply(root, client)).unwrap());
                seen.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(matches!(
                    result.recv_timeout(TEST_DEADLINE * 2),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                release.send(()).unwrap();
                let receipt = worker.join().unwrap();
                let (value, text) = outcome(result.recv_timeout(Duration::from_secs(5)).unwrap());
                assert_eq!(value["state"], "done", "{value}");
                assert_eq!(value["data"]["path"], receipt["path"]);
                let path = PathBuf::from(receipt["path"].as_str().unwrap());
                assert_eq!(value["data"]["bytes"], fs::metadata(&path).unwrap().len());
                assert_eq!(
                    value["data"]["sha256"],
                    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
                );
                assert_eq!(value["data"]["integrity_ok"], true);
                assert_eq!(client.turn_timeout(), TEST_DEADLINE);
                eprintln!("slow success: {text}");
            });
        });
    }

    #[test]
    fn stopping_waiting_is_uncertain_and_list_and_verify_find_the_finished_copy() {
        slow_backup_fixture(|root, client, release, seen, worker| {
            let (value, text) = outcome(daemon_reply(
                root,
                &client.clone().with_backup_timeout(TEST_DEADLINE),
            ));
            seen.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(value["state"], "uncertain", "{value}");
            assert_eq!(value["postcondition"]["checked"], false);
            assert_eq!(value["postcondition"]["holds"], Value::Null);
            assert_eq!(value["data"]["requested_at_ms"], BACKUP_TEST_MS);
            assert!(value.get("error").is_none(), "{value}");
            assert!(
                text.contains("may still be working")
                    && text.contains("created since 2026-12-14T10:30:00Z")
            );
            assert!(!text.contains("could not back up") && !text.contains("ouro-v2 down"));
            assert!(!backups_dir(root).join(backup_name(BACKUP_TEST_MS)).exists());
            eprintln!("stopped waiting: {text}");
            release.send(()).unwrap();
            let receipt = worker.join().unwrap();
            let list = value["next"][0]["command"].as_str().unwrap();
            assert!(list.starts_with("ouro-v2 backup list --bundle "));
            let call = |args: &[&str]| {
                let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
                let out = crate::run(&args, &mut io::Cursor::new(Vec::new()));
                assert_eq!(out.exit, crate::EXIT_DONE, "{out:?}");
                serde_json::from_str::<Value>(&out.stdout).unwrap()
            };
            let listed = call(&[
                "backup",
                "list",
                "--bundle",
                root.to_str().unwrap(),
                "--json",
            ]);
            assert_eq!(
                listed["data"]["count"], 2,
                "the old copy is not the pending result"
            );
            assert_eq!(listed["data"]["backups"][0]["path"], receipt["path"]);
            let verified = call(&[
                "backup",
                "verify",
                receipt["path"].as_str().unwrap(),
                "--bundle",
                root.to_str().unwrap(),
                "--json",
            ]);
            assert_eq!(verified["data"]["sha256"], receipt["sha256"]);
            assert_eq!(verified["data"]["integrity_ok"], true);
            eprintln!(
                "finished copy observed without another backup: {}",
                verified["summary"]
            );
        });
    }

    #[test]
    fn a_disconnected_or_unusable_daemon_reply_is_not_a_failed_backup() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client =
            ControlClient::new(format!("http://{}", listener.local_addr().unwrap()), "test")
                .with_backup_timeout(Duration::from_secs(5));
        let worker = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = String::new();
            io::BufReader::new(&mut peer)
                .read_line(&mut request)
                .unwrap();
            assert!(request.starts_with("POST /v1/backup "));
            peer.shutdown(std::net::Shutdown::Both).unwrap();
        });
        let (value, text) = outcome(daemon_reply(dir.path(), &client));
        worker.join().unwrap();
        assert_eq!(value["state"], "uncertain", "{value}");
        assert_eq!(value["postcondition"]["holds"], Value::Null);
        assert!(!text.contains("could not back up") && !text.contains("ouro-v2 down"));

        for body in ["{\"ok\":true}", "not json"] {
            let dir = tempfile::tempdir().unwrap();
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let client = ControlClient::new(format!("http://{}", server.server_addr()), "test")
                .with_backup_timeout(Duration::from_secs(5));
            let worker = thread::spawn(move || {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                request
                    .respond(tiny_http::Response::from_string(body))
                    .unwrap();
            });
            let (value, text) = outcome(daemon_reply(dir.path(), &client));
            worker.join().unwrap();
            assert_eq!(value["state"], "uncertain", "{value}");
            assert_eq!(value["postcondition"]["holds"], Value::Null);
            assert!(!text.contains("could not back up") && !text.contains("ouro-v2 down"));
        }
    }

    #[test]
    fn daemon_backup_preserves_address_and_redirect_guards_with_either_wait() {
        for bounded in [false, true] {
            let client = ControlClient::new("http://127.0.0.1", "test");
            let client = if bounded {
                client.with_backup_timeout(TEST_DEADLINE)
            } else {
                client
            };
            assert!(
                matches!(client.backup(None), Err(BackupError::Unconfirmed(problem))
                    if problem.contains("needs a host and a port"))
            );

            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let client = ControlClient::new(format!("http://{}", server.server_addr()), "test");
            let client = if bounded {
                client.with_backup_timeout(Duration::from_secs(5))
            } else {
                client
            };
            let worker = thread::spawn(move || {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/backup");
                request
                    .respond(
                        tiny_http::Response::from_string("{}")
                            .with_status_code(302)
                            .with_header(
                                tiny_http::Header::from_bytes("Location", "/again").unwrap(),
                            ),
                    )
                    .unwrap();
                let repeated = server.recv_timeout(TEST_DEADLINE * 2).unwrap();
                if let Some(request) = repeated {
                    request
                        .respond(tiny_http::Response::from_string("{}"))
                        .unwrap();
                    true
                } else {
                    false
                }
            });
            let result = client.backup(None);
            assert!(!worker.join().unwrap(), "backup followed a redirect");
            assert!(matches!(result, Err(BackupError::Rejected(problem))
                    if problem.contains("HTTP 302")));
        }
    }

    #[test]
    fn backup_names_carry_the_utc_time_to_the_millisecond_and_read_back() {
        // 2026-12-14T10:30:00.123Z, as ouro-arc names the backups it keeps.
        let ms = 1_797_244_200_123;
        assert_eq!(backup_name(ms), "ouro-20261214T103000.123Z.db");
        assert_eq!(named_ms(&backup_name(ms)), Some(ms));
        assert_eq!(named_ms(&backup_name(0)), Some(0));
        for other in [
            "before-upgrade.db",
            "ouro-20261214T103000Z.db",
            "ouro-2026121xT103000.123Z.db",
            "ouro-20261314T103000.123Z.db",
            "ouro-20261214T103000.123Z.db-wal",
        ] {
            assert_eq!(named_ms(other), None, "{other}");
        }
    }

    #[test]
    fn sizes_read_as_finder_shows_them() {
        assert_eq!(size(0), "0 bytes");
        assert_eq!(size(1), "1 byte");
        assert_eq!(size(999), "999 bytes");
        assert_eq!(size(1000), "1.0 KB");
        assert_eq!(size(303_104), "303.1 KB");
        assert_eq!(size(999_940), "999.9 KB");
        assert_eq!(size(999_960), "1.0 MB");
        assert_eq!(size(12_500_000), "12.5 MB");
        assert_eq!(size(2_000_000_000), "2.0 GB");
        assert_eq!(size(7_000_000_000_000_000), "7000.0 TB");
    }

    #[test]
    fn sidecars_add_to_the_file_name() {
        assert_eq!(
            sidecar(Path::new("state").join("ouro.db").as_path(), "-wal"),
            Path::new("state").join("ouro.db-wal")
        );
    }
}
