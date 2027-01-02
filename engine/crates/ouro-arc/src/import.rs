//! v1 `arc/` importer.
//!
//! Walks `<bundle>/arc/` recursively per the RFC table (see `docs/rfc/0001-...md`, "Arc
//! migration and git sync"), one SQLite transaction per destination table, strict parsing,
//! quarantine for anything that fails, generation 1 plus source path and SHA-256 per record.
//! Re-running changes nothing. Original files are never modified or deleted.
//!
//! The snapshot exporter writes the *same nested layout* this importer reads (plus the v2-only
//! dirs `habits/`, `scheduled-tasks/`), so `rebuild_from_snapshots` is just this
//! importer. `arc/SUMMARY.md` (generated) and `flight-recorder/latest.json` (regenerated) are
//! recognised and skipped; hidden files are skipped; a `.mutation` entry anywhere refuses the
//! import with [`ArcError::V1LockHeld`].

use crate::bundle::{ARC_IMPORT_KEY, ENGINE_V2, MIGRATIONS_KEY, meta_path, read_meta, write_meta};
use crate::error::{ArcError, Result, io_err};
use crate::schema::SCHEMA_VERSION;
use crate::store::{
    ArcStore, KIND_CARES, KIND_CONTEXT_LOSS_SENTINEL, KIND_EPISODES, KIND_EVOLUTION_CASES,
    KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS,
    KIND_PRESENCE, KIND_SCHEDULED_TASKS, Target,
};
use crate::util::{is_day, sha256_hex, to_i64, validate_id};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub const IMPORTER_VERSION: u32 = 1;
pub const RECEIPT_NAME: &str = "arc-v1-import";
const KNOWN_GENERIC: &[&str] = &[
    crate::places::SOURCES,
    "claims",
    "awaiting/habits",
    "history",
    "friends/state",
    "tasks",
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Bundle-relative path with forward slashes.
    pub path: String,
    /// `quarantined`, `conflict` or `skipped`.
    pub code: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReceipt {
    pub importer_version: u32,
    pub schema_version: u32,
    /// Valid records per kind present in the source (new plus already imported).
    pub counts: BTreeMap<String, u64>,
    /// Bundle-relative paths copied under `state/quarantine/`.
    pub quarantined: Vec<String>,
    /// Generic `arc_records` kinds that are not part of the documented v1 layout.
    pub unknown_kinds: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
    /// Newly inserted this run (not persisted: a second run reports zeros).
    #[serde(skip)]
    pub inserted: BTreeMap<String, u64>,
}

#[derive(Default)]
struct Scan {
    files: Vec<Vec<String>>,
    locks: Vec<PathBuf>,
    skipped: Vec<Diagnostic>,
}

fn walk(dir: &Path, rel: &mut Vec<String>, scan: &mut Scan) -> Result<()> {
    let mut entries = std::fs::read_dir(dir)
        .map_err(|e| io_err(dir, e))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| io_err(dir, e))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(name) = entry.file_name().into_string() else {
            scan.skipped.push(Diagnostic {
                path: path.display().to_string(),
                code: "skipped".into(),
                detail: "file name is not valid UTF-8".into(),
            });
            continue;
        };
        if name == ".mutation" {
            scan.locks.push(path);
            continue;
        }
        let ft = entry.file_type().map_err(|e| io_err(&path, e))?;
        rel.push(name.clone());
        if ft.is_symlink() {
            scan.skipped.push(Diagnostic {
                path: format!("arc/{}", rel.join("/")),
                code: "skipped".into(),
                detail: "symlinks are not followed".into(),
            });
        } else if name.starts_with('.') {
        } else if ft.is_dir() {
            walk(&path, rel, scan)?;
        } else if ft.is_file() {
            scan.files.push(rel.clone());
        }
        rel.pop();
    }
    Ok(())
}

/// Lists v1 `.mutation` lock entries under `<bundle>/arc/` (empty when nothing holds the bundle).
pub fn find_v1_locks(bundle_dir: &Path) -> Result<Vec<PathBuf>> {
    let arc = bundle_dir.join("arc");
    let mut scan = Scan::default();
    if arc.is_dir() {
        walk(&arc, &mut Vec::new(), &mut scan)?;
    }
    Ok(scan.locks)
}

enum Route {
    Ignore,
    Record {
        kind: String,
        id: String,
        generic: bool,
    },
    Trace(String),
    /// A day, and the machine whose events they are when the name says.
    Events(String, Option<String>),
    Invalid(String),
}

fn strip_ext<'a>(name: &'a str, ext: &str) -> Option<&'a str> {
    name.strip_suffix(ext).filter(|s| !s.is_empty())
}

/// The day and the machine in the name of an events file, `<day>` or `<day>.<machine>`.
pub(crate) fn events_of(name: &str) -> Option<(&str, Option<&str>)> {
    let (day, machine) = match name.split_once('.') {
        Some((day, machine)) => (day, Some(machine)),
        None => (name, None),
    };
    (is_day(day) && machine.is_none_or(crate::machine::names_a_file)).then_some((day, machine))
}

fn route(parts: &[String]) -> Route {
    let p: Vec<&str> = parts.iter().map(String::as_str).collect();
    let typed = |kind: &str, rest: &[&str]| -> Route {
        let joined = rest.join("/");
        match strip_ext(&joined, ".json") {
            Some(id) => match validate_id("record id", id) {
                Ok(()) => Route::Record {
                    kind: kind.into(),
                    id: id.into(),
                    generic: false,
                },
                Err(e) => Route::Invalid(e.to_string()),
            },
            None => Route::Invalid("expected a `.json` record file".into()),
        }
    };
    match p.as_slice() {
        ["SUMMARY.md"] | ["flight-recorder", "latest.json"] => Route::Ignore,
        ["obligations", "inner", rest @ ..] if !rest.is_empty() => {
            typed(KIND_OBLIGATIONS_INNER, rest)
        }
        ["obligations", rest @ ..] if !rest.is_empty() => typed(KIND_OBLIGATIONS, rest),
        ["cares", rest @ ..] if !rest.is_empty() => typed(KIND_CARES, rest),
        ["intentions" | "commitments", rest @ ..] if !rest.is_empty() => {
            typed(KIND_OBLIGATIONS_INNER, rest)
        }
        ["episodes", rest @ ..] if !rest.is_empty() => typed(KIND_EPISODES, rest),
        ["packets", rest @ ..] if !rest.is_empty() => typed(KIND_PACKETS, rest),
        ["habits", rest @ ..] if !rest.is_empty() => typed(KIND_HABITS, rest),
        ["scheduled-tasks", rest @ ..] if !rest.is_empty() => typed(KIND_SCHEDULED_TASKS, rest),
        ["evolution", "cases", rest @ ..] if !rest.is_empty() => typed(KIND_EVOLUTION_CASES, rest),
        ["flight-recorder", "habit-receipts", rest @ ..] if !rest.is_empty() => {
            typed(KIND_HABIT_RECEIPTS, rest)
        }
        ["flight-recorder", "context-loss-sentinel", rest @ ..] if !rest.is_empty() => {
            typed(KIND_CONTEXT_LOSS_SENTINEL, rest)
        }
        ["evolution", "traces", f] => match strip_ext(f, ".jsonl") {
            Some(case) if validate_id("evolution case id", case).is_ok() => {
                Route::Trace(case.into())
            }
            _ => Route::Invalid("expected `<case-id>.jsonl`".into()),
        },
        ["flight-recorder", "events", f] => match strip_ext(f, ".jsonl") {
            Some(name) => match events_of(name) {
                Some((day, machine)) => Route::Events(day.into(), machine.map(Into::into)),
                None => Route::Invalid(
                    "expected `<YYYY-MM-DD>.jsonl` or `<YYYY-MM-DD>.<machine>.jsonl`".into(),
                ),
            },
            None => Route::Invalid("expected a `.jsonl` file".into()),
        },
        _ => {
            let (kind, rest): (String, &[&str]) = match p.as_slice() {
                ["awaiting", "habits", rest @ ..] if !rest.is_empty() => {
                    ("awaiting/habits".into(), rest)
                }
                ["friends", "state", rest @ ..] if !rest.is_empty() => {
                    ("friends/state".into(), rest)
                }
                [top, rest @ ..] if !rest.is_empty() => ((*top).into(), rest),
                rest => ("_root".into(), rest),
            };
            let joined = rest.join("/");
            let id = strip_ext(&joined, ".jsonl").or_else(|| strip_ext(&joined, ".json"));
            match id {
                Some(id) if validate_id("record id", id).is_ok() => Route::Record {
                    kind,
                    id: id.into(),
                    generic: true,
                },
                _ => Route::Invalid("expected a `.json` or `.jsonl` file".into()),
            }
        }
    }
}

fn parse_json(bytes: &[u8]) -> std::result::Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())?;
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// Typed records are JSON objects; an `id` field, when present, must match the file name.
fn parse_typed(bytes: &[u8], id: &str) -> std::result::Result<Value, String> {
    let value = parse_json(bytes)?;
    let Value::Object(map) = &value else {
        return Err("record is not a JSON object".into());
    };
    match map.get("id") {
        None => {}
        Some(Value::String(s)) if id.rsplit('/').next() == Some(s.as_str()) => {}
        Some(other) => {
            return Err(format!(
                "`id` field {other} does not match file name `{id}`"
            ));
        }
    }
    Ok(value)
}

type Lines = (Vec<(i64, Value)>, Vec<String>);

fn parse_lines(bytes: &[u8]) -> std::result::Result<Lines, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())?;
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let n = i64::try_from(idx + 1).unwrap_or(i64::MAX);
        match serde_json::from_str(line) {
            Ok(v) => good.push((n, v)),
            Err(e) => bad.push(format!("line {n}: {e}")),
        }
    }
    Ok((good, bad))
}

struct RecItem {
    kind: String,
    id: String,
    body: Value,
    /// Bundle-relative source file.
    source: String,
    /// Path relative to `arc/` (the generic table's key).
    arc_path: String,
    sha: String,
}

/// A trace's lines.
struct LineItem {
    key: String,
    lines: Vec<(i64, Value)>,
    source: String,
    sha: String,
}

struct EventsItem {
    /// Whose events they are, when the file's name says.
    machine: Option<String>,
    lines: Vec<Value>,
    source: String,
    sha: String,
}

#[derive(Default)]
struct Group {
    recs: Vec<RecItem>,
    lines: Vec<LineItem>,
    /// By day.
    events: BTreeMap<String, Vec<EventsItem>>,
}

#[derive(Default)]
struct GroupResult {
    counts: BTreeMap<String, u64>,
    inserted: BTreeMap<String, u64>,
    conflicts: Vec<(String, String)>,
}

fn count_key(kind: &str, generic: bool) -> String {
    if generic {
        format!("arc_records/{kind}")
    } else {
        kind.to_string()
    }
}

fn apply_group(tx: &crate::store::Tx<'_>, group: &Group, out: &mut GroupResult) -> Result<()> {
    for item in &group.recs {
        let t = Target::resolve(&item.kind)?;
        let key = count_key(&item.kind, t.is_generic());
        let canonical = serde_json::to_string(&item.body)?;
        match tx.get_raw(&t, &item.id)? {
            None => {
                let sp = if t.is_generic() {
                    &item.arc_path
                } else {
                    &item.source
                };
                tx.insert_raw(&t, &item.id, &canonical, sp, Some(&item.sha), false)?;
                *out.inserted.entry(key.clone()).or_default() += 1;
                *out.counts.entry(key).or_default() += 1;
            }
            Some(raw) => {
                let path_differs =
                    t.is_generic() && raw.source_path.as_deref() != Some(item.arc_path.as_str());
                let existing: Value =
                    serde_json::from_str(&raw.body).map_err(|e| ArcError::CorruptRow {
                        table: t.table.into(),
                        id: item.id.clone(),
                        detail: e.to_string(),
                    })?;
                let same =
                    raw.source_sha.as_deref() == Some(item.sha.as_str()) || existing == item.body;
                if path_differs {
                    out.conflicts.push((
                        item.source.clone(),
                        format!("id `{}` is already imported from another file", item.id),
                    ));
                } else if same {
                    *out.counts.entry(key).or_default() += 1;
                } else {
                    out.conflicts.push((
                        item.source.clone(),
                        "differs from the record already in state/ouro.db; not overwritten".into(),
                    ));
                }
            }
        }
    }
    for (day, files) in &group.events {
        add_events(tx, day, files, out)?;
    }
    for item in &group.lines {
        let c = tx.conn();
        let mut conflicted = false;
        for (seq, value) in &item.lines {
            let body = serde_json::to_string(value)?;
            let changed = c.execute(
                "INSERT OR IGNORE INTO evolution_trace_lines \
                 (case_id, seq, body, source_path, source_sha256) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![item.key, seq, body, item.source, item.sha],
            )?;
            if changed == 1 {
                *out.inserted
                    .entry("evolution_trace_lines".into())
                    .or_default() += 1;
            } else {
                let existing: String = c.query_row(
                    "SELECT body FROM evolution_trace_lines WHERE case_id = ?1 AND seq = ?2",
                    params![item.key, seq],
                    |r| r.get(0),
                )?;
                let existing: Value =
                    serde_json::from_str(&existing).map_err(|e| ArcError::CorruptRow {
                        table: "evolution_trace_lines".into(),
                        id: format!("{}#{seq}", item.key),
                        detail: e.to_string(),
                    })?;
                conflicted |= existing != *value;
            }
            *out.counts
                .entry("evolution_trace_lines".into())
                .or_default() += 1;
        }
        if conflicted {
            out.conflicts.push((
                item.source.clone(),
                "lines differ from those already in state/ouro.db; not overwritten".into(),
            ));
        }
    }
    Ok(())
}

/// Adds the lines of a day's files that the database doesn't have. One line can be in another file
/// than the one it came from, and two equal ones can both be real, so they are counted over the
/// whole day.
fn add_events(
    tx: &crate::store::Tx<'_>,
    day: &str,
    files: &[EventsItem],
    out: &mut GroupResult,
) -> Result<()> {
    // The day's shared file first, then this machine's own, then the others'.
    let here = crate::machine::remembered(tx)?;
    let mut files = Vec::from_iter(files);
    files.sort_by_key(|file| file.machine.as_ref().map(|m| here.as_ref() != Some(m)));
    let mut known: HashMap<Value, usize> = HashMap::new();
    for event in tx.flight_events(day)? {
        *known.entry(event).or_default() += 1;
    }
    for file in files {
        for event in &file.lines {
            *out.counts.entry("flight_events".into()).or_default() += 1;
            if let Some(more) = known.get_mut(event).filter(|n| **n > 0) {
                *more -= 1;
                continue;
            }
            let seq = tx.append_flight_event(day, event)?;
            tx.conn().execute(
                "UPDATE flight_events SET source_path = ?3, source_sha256 = ?4 \
                 WHERE day = ?1 AND seq = ?2",
                params![day, to_i64(seq, "event number")?, file.source, file.sha],
            )?;
            *out.inserted.entry("flight_events".into()).or_default() += 1;
        }
    }
    Ok(())
}

fn quarantine(bundle_dir: &Path, rel: &str) -> Result<()> {
    let src = bundle_dir.join(rel);
    let dest = bundle_dir.join("state").join("quarantine").join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    std::fs::copy(&src, &dest).map_err(|e| io_err(&src, e))?;
    Ok(())
}

/// Imports a v1 `arc/` tree (and `state/presence/self.json`) into `store`. See module docs.
pub fn import_v1_arc(bundle_dir: &Path, store: &ArcStore) -> Result<ImportReceipt> {
    let arc = bundle_dir.join("arc");
    let mut scan = Scan::default();
    if arc.is_dir() {
        walk(&arc, &mut Vec::new(), &mut scan)?;
    }
    if !scan.locks.is_empty() {
        return Err(ArcError::V1LockHeld { locks: scan.locks });
    }

    let mut groups: BTreeMap<&'static str, Group> = BTreeMap::new();
    let mut quarantined: BTreeSet<String> = BTreeSet::new();
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    let mut diagnostics = scan.skipped;
    let mut reject = |rel: &str, detail: String, diagnostics: &mut Vec<Diagnostic>| {
        quarantined.insert(rel.to_string());
        diagnostics.push(Diagnostic {
            path: rel.to_string(),
            code: "quarantined".into(),
            detail,
        });
    };

    // Intentions and commitments are promises now. Where a bundle holds both, the promise is the
    // newer record, so it is read first and wins.
    scan.files
        .sort_by_key(|parts| ["intentions", "commitments"].contains(&parts[0].as_str()));
    for parts in &scan.files {
        let arc_path = parts.join("/");
        let source = format!("arc/{arc_path}");
        let file = arc.join(parts.iter().collect::<PathBuf>());
        let bytes = std::fs::read(&file).map_err(|e| io_err(&file, e))?;
        let sha = sha256_hex(&bytes);
        match route(parts) {
            Route::Ignore => {}
            Route::Invalid(detail) => reject(&source, detail, &mut diagnostics),
            Route::Record { kind, id, generic } => {
                let is_jsonl = generic && arc_path.ends_with(".jsonl");
                let parsed = if is_jsonl {
                    parse_lines(&bytes).and_then(|(good, bad)| {
                        if bad.is_empty() {
                            Ok(Value::Array(good.into_iter().map(|(_, v)| v).collect()))
                        } else {
                            Err(bad.join("; "))
                        }
                    })
                } else if generic {
                    parse_json(&bytes)
                } else {
                    parse_typed(&bytes, &id)
                };
                match parsed {
                    Err(detail) => reject(&source, detail, &mut diagnostics),
                    Ok(body) => {
                        if generic && !KNOWN_GENERIC.contains(&kind.as_str()) {
                            unknown.insert(kind.clone());
                        }
                        let table = Target::resolve(&kind)?.table;
                        groups.entry(table).or_default().recs.push(RecItem {
                            kind,
                            id,
                            body,
                            source,
                            arc_path,
                            sha,
                        });
                    }
                }
            }
            Route::Events(day, machine) => match parse_lines(&bytes) {
                Err(detail) => reject(&source, detail, &mut diagnostics),
                Ok((lines, bad)) => {
                    if !bad.is_empty() {
                        reject(&source, bad.join("; "), &mut diagnostics);
                    }
                    let days = &mut groups.entry("flight_events").or_default().events;
                    days.entry(day).or_default().push(EventsItem {
                        machine,
                        lines: lines.into_iter().map(|(_, event)| event).collect(),
                        source,
                        sha,
                    });
                }
            },
            Route::Trace(key) => match parse_lines(&bytes) {
                Err(detail) => reject(&source, detail, &mut diagnostics),
                Ok((lines, bad)) => {
                    if !bad.is_empty() {
                        reject(&source, bad.join("; "), &mut diagnostics);
                    }
                    let table = "evolution_trace_lines";
                    groups.entry(table).or_default().lines.push(LineItem {
                        key,
                        lines,
                        source,
                        sha,
                    });
                }
            },
        }
    }

    let presence = bundle_dir.join("state").join("presence").join("self.json");
    if presence.is_file() {
        let bytes = std::fs::read(&presence).map_err(|e| io_err(&presence, e))?;
        let source = "state/presence/self.json".to_string();
        match parse_typed(&bytes, "self") {
            Err(detail) => reject(&source, detail, &mut diagnostics),
            Ok(body) => groups.entry("presence").or_default().recs.push(RecItem {
                kind: KIND_PRESENCE.into(),
                id: "self".into(),
                body,
                arc_path: String::new(),
                source,
                sha: sha256_hex(&bytes),
            }),
        }
    }

    let mut counts = BTreeMap::new();
    let mut inserted: BTreeMap<String, u64> = BTreeMap::new();
    for group in groups.values() {
        let mut result = GroupResult::default();
        store.transaction(|tx| {
            result = GroupResult::default();
            apply_group(tx, group, &mut result)
        })?;
        for (k, v) in result.counts {
            *counts.entry(k).or_default() += v;
        }
        for (k, v) in result.inserted {
            *inserted.entry(k).or_default() += v;
        }
        for (path, detail) in result.conflicts {
            reject(&path, detail.clone(), &mut diagnostics);
            if let Some(d) = diagnostics.last_mut() {
                d.code = "conflict".into();
            }
        }
    }

    for rel in &quarantined {
        quarantine(bundle_dir, rel)?;
    }
    diagnostics.sort();
    diagnostics.dedup();
    let receipt = ImportReceipt {
        importer_version: IMPORTER_VERSION,
        schema_version: SCHEMA_VERSION,
        counts,
        quarantined: quarantined.into_iter().collect(),
        unknown_kinds: unknown.into_iter().collect(),
        diagnostics,
        inserted,
    };

    let body = serde_json::to_value(&receipt)?;
    store.put_migration_receipt(RECEIPT_NAME, &body)?;
    write_engine_marker(bundle_dir, &body)?;
    Ok(receipt)
}

/// Merges the engine marker and receipt into `bundle-meta.json`, keeping every other key and
/// remembering the v1 engine value under `previousEngine` so rollback can restore it.
fn write_engine_marker(bundle_dir: &Path, receipt: &Value) -> Result<()> {
    let path = meta_path(bundle_dir);
    let mut meta = read_meta(&path)?;
    let engine = meta.get("engine").cloned();
    if engine.as_ref().and_then(Value::as_str) != Some(ENGINE_V2) {
        meta.insert("previousEngine".into(), engine.unwrap_or(Value::Null));
    }
    meta.insert("engine".into(), Value::String(ENGINE_V2.into()));
    let migrations = meta
        .entry(MIGRATIONS_KEY.to_string())
        .or_insert_with(|| Value::Object(Default::default()));
    let Value::Object(m) = migrations else {
        return Err(ArcError::BundleMeta {
            path,
            detail: format!("`{MIGRATIONS_KEY}` is not a JSON object"),
        });
    };
    m.insert(ARC_IMPORT_KEY.into(), receipt.clone());
    write_meta(&path, meta)
}
