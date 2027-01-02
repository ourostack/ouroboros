//! Deterministic git-sync snapshot exporter.
//!
//! Writes the nested layout the v1 importer reads (so `rebuild_from_snapshots` is the same
//! importer): one pretty-printed, key-sorted JSON file per record, JSONL for evolution traces
//! and flight-recorder days, plus `arc/SUMMARY.md`. No timestamps are invented, and identical
//! state yields byte-identical files. Record `generation` is a machine-local concurrency
//! token and is not exported (rebuilt records start at generation 1). Presence, jobs,
//! journals, approvals, notice state and counters are machine-local runtime state and are
//! never exported; neither is `state/ouro.db*`.
//!
//! Several copies of one agent can each write these files and share them through git, so each
//! machine has its own file of a day's events, `<day>.<machine>.jsonl`. A plain `<day>.jsonl`,
//! from before, is no longer written. What it or another machine's file holds is not written
//! again. A task's file that another copy brought further stays as it is.
//!
//! A file already on disk whose parsed content equals the record is left untouched, so a v1
//! original with the same data keeps its bytes; a changed record is rewritten atomically.

use crate::bundle::assert_state_ignored;
use crate::error::{Result, io_err};
use crate::import::{ImportReceipt, events_of, import_v1_arc};
use crate::machine::{names_a_file, remembered};
use crate::schedule::{ScheduledTask, parse_iso8601_utc_ms};
use crate::store::{
    ArcStore, KIND_CARES, KIND_CONTEXT_LOSS_SENTINEL, KIND_EPISODES, KIND_EVOLUTION_CASES,
    KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS,
    KIND_SCHEDULED_TASKS, Record, Tx,
};
use crate::util::{pretty_json, sha256_hex, write_atomic};
use ouro_core::Clock;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

const EXPORTED_KINDS: &[(&str, &str)] = &[
    (KIND_OBLIGATIONS, "obligations"),
    (KIND_OBLIGATIONS_INNER, "obligations/inner"),
    (KIND_CARES, "cares"),
    (KIND_EPISODES, "episodes"),
    (KIND_PACKETS, "packets"),
    (KIND_HABITS, "habits"),
    (KIND_SCHEDULED_TASKS, "scheduled-tasks"),
    (KIND_EVOLUTION_CASES, "evolution/cases"),
    (KIND_HABIT_RECEIPTS, "flight-recorder/habit-receipts"),
    (
        KIND_CONTEXT_LOSS_SENTINEL,
        "flight-recorder/context-loss-sentinel",
    ),
];

pub const SUMMARY_FILE: &str = "SUMMARY.md";
const EVENTS: &str = "flight-recorder/events/";
const TASKS: &str = "scheduled-tasks/";
const SNAPSHOT_MANIFEST_KEY: &str = "snapshot_manifest";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportOptions {
    /// Prune stale files previously exported by `ouro-arc` whose live record was deleted.
    /// Untouched v1 originals and externally modified files are never deleted.
    pub prune_stale: bool,
    /// Require `<bundle>/.gitignore` to ignore `state/` before exporting (git-sync safety).
    pub require_state_ignored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExportReceipt {
    /// Paths relative to `arc/` that were created or rewritten.
    pub written: Vec<String>,
    /// Paths already holding equal content.
    pub unchanged: Vec<String>,
    /// Stale previously exported paths removed when `prune_stale` is enabled.
    pub removed: Vec<String>,
    /// Stale previously exported paths left untouched because disk bytes changed externally.
    pub skipped_modified: Vec<String>,
}

#[derive(Clone)]
enum Content {
    Json(Value),
    Lines(Vec<Value>),
    Events(DayEvents),
    Text(String),
}

/// What this machine knows of one day, for its own file of it. Events from another machine's
/// file are left out.
#[derive(Clone)]
struct DayEvents {
    day: String,
    /// Each in the order it was kept, and whether it came from the day's shared file, which
    /// doesn't say whose it is.
    events: Vec<(Value, bool)>,
    /// The other machines' files of the day.
    others: Vec<PathBuf>,
}

impl DayEvents {
    fn read(tx: &Tx<'_>, day: &str, machine: &str) -> Result<Self> {
        let mut rows = tx.conn().prepare_cached(
            "SELECT body, source_path FROM flight_events WHERE day = ?1 ORDER BY seq",
        )?;
        let rows = rows.query_map([day], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (body, source) = row?;
            let named = source.as_deref().map(|source| {
                let name = source.rsplit('/').next().unwrap_or_default();
                events_of(name.trim_end_matches(".jsonl")).and_then(|(_, machine)| machine)
            });
            match named {
                Some(Some(theirs)) if theirs != machine => {}
                named => events.push((serde_json::from_str(&body)?, named == Some(None))),
            }
        }
        Ok(Self {
            day: day.into(),
            events,
            others: Vec::new(),
        })
    }

    /// The lines that this machine's file at `path` is to hold: what the shared file lacks. Every
    /// event has its time, so an equal line in two machines' files is one event, and the file of
    /// the machine whose name comes first keeps it. Each copy can tell which that is, so two never
    /// take turns. One file can hold an equal line twice, so lines are counted.
    fn publish<T>(
        &self,
        bundle: &Path,
        path: &Path,
        write: impl FnOnce(&str) -> Result<T>,
    ) -> Result<T> {
        let folder = path.parent().unwrap_or(path);
        let shared_path = folder.join(format!("{}.jsonl", self.day));
        let shared = lines_on_disk(&shared_path);
        let here = lines_on_disk(path);
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for file in &self.others {
            let lines = lines_on_disk(file);
            if file.as_path() < path {
                before.extend(lines);
            } else {
                after.extend(lines);
            }
        }
        let mut all = String::new();
        let events = self.events.iter().map(|(event, _)| event);
        let files = shared.iter().chain(&here).chain(&before).chain(&after);
        for line in events.chain(files) {
            all.push_str(&serde_json::to_string(line)?);
            all.push('\n');
        }
        // All of them at once, as a secret is hidden here and may not be yet in the files.
        let state = bundle.join("state");
        let (done, shows) = crate::with_hidden_history(&state, &all, |hidden| {
            let mut lines = hidden.lines();
            // unseen: splits the lines up again, and each part is used whole
            let mut next = |n: usize| Vec::from_iter(lines.by_ref().take(n));
            let mine = next(self.events.len());
            let in_shared = next(shared.len());
            let shows = shared.iter().zip(&in_shared).any(|(line, hidden)| {
                serde_json::from_str::<Value>(hidden).is_ok_and(|hidden| hidden != *line)
            });
            let count = |lines: Vec<&str>| {
                let mut counts: HashMap<String, usize> = HashMap::new();
                for line in lines {
                    *counts.entry(line.to_owned()).or_default() += 1;
                }
                counts
            };
            let mut shared = count(in_shared);
            let mut here = count(next(here.len()));
            let mut before = count(next(before.len()));
            let mut after = count(next(after.len()));
            let mut keep = vec![true; mine.len()];
            for from_shared in [true, false] {
                for (i, line) in mine.iter().enumerate() {
                    if self.events[i].1 == from_shared {
                        let held = take_one(&mut shared, line) || take_one(&mut before, line);
                        // Its own machine has one that isn't here yet, unless that goes first too.
                        keep[i] = !(held
                            || from_shared
                                && !take_one(&mut here, line)
                                && take_one(&mut after, line));
                    }
                }
            }
            let kept = mine.iter().zip(keep).filter(|(_, keep)| *keep);
            let kept = kept.map(|(line, _)| format!("{line}\n"));
            (write(&kept.collect::<String>()), shows)
        })?;
        // No export renders the shared file again, and git can bring back a secret hidden in it. Each
        // line by itself, as one that isn't JSON would have the rest searched as plain text.
        if shows && let Ok(text) = std::fs::read_to_string(&shared_path) {
            let hide = |hidden: &str| format!("{}\n", hidden.trim_end());
            let lines = text.lines();
            let hidden = lines.map(|line| crate::with_hidden_history(&state, line, hide));
            let hidden = hidden.collect::<Result<String>>()?;
            write_atomic(&shared_path, hidden.as_bytes())?;
        }
        done
    }
}

/// Each day's files that are some machine's own.
fn machine_files(folder: &Path) -> HashMap<String, Vec<PathBuf>> {
    let mut files: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((day, Some(_))) = name.strip_suffix(".jsonl").and_then(events_of) {
            files.entry(day.into()).or_default().push(entry.path());
        }
    }
    files
}

fn take_one(counts: &mut HashMap<String, usize>, line: &str) -> bool {
    let left = counts.get_mut(line).filter(|n| **n > 0);
    left.map(|n| *n -= 1).is_some()
}

/// The JSON lines of a file, without any that can't be read.
fn lines_on_disk(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines = text.lines().map(serde_json::from_str);
    lines.filter_map(std::result::Result::ok).collect()
}

fn merge_habit_last_run(rel: &str, path: &Path, content: &mut Content) {
    if !rel.starts_with("habits/") || !rel.ends_with(".json") {
        return;
    }
    let Content::Json(store) = content else {
        return;
    };
    let Some(existing) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return;
    };
    let merge = |store_object: &mut serde_json::Map<String, Value>,
                 existing_object: &serde_json::Map<String, Value>| {
        for key in ["lastRun", "last_run"] {
            let Some(store_time) = store_object.get(key) else {
                continue;
            };
            let Some(existing_time) = existing_object.get(key) else {
                continue;
            };
            let (Some(store_ms), Some(existing_ms)) =
                (run_time_ms(store_time), run_time_ms(existing_time))
            else {
                continue;
            };
            if existing_ms > store_ms {
                store_object.insert(key.to_string(), existing_time.clone());
            }
        }
    };

    let Some(store_object) = store.as_object_mut() else {
        return;
    };
    let Some(existing_object) = existing.as_object() else {
        return;
    };
    merge(store_object, existing_object);
    if let (Some(store_frontmatter), Some(existing_frontmatter)) = (
        store_object
            .get_mut("frontmatter")
            .and_then(Value::as_object_mut),
        existing_object
            .get("frontmatter")
            .and_then(Value::as_object),
    ) {
        merge(store_frontmatter, existing_frontmatter);
    }
}

/// Another machine's copy may have seen a habit first, and sync keeps the earlier time. This copy
/// must not write its own later one back over it.
fn keep_earlier_first_due(rel: &str, path: &Path, content: &mut Content) {
    if !rel.starts_with("habit_first_due/") {
        return;
    }
    let Content::Json(store) = content else {
        return;
    };
    let Some(existing) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return;
    };
    if existing["cadence"] == store["cadence"]
        && let (Some(theirs), Some(ours)) = (existing["at_ms"].as_u64(), store["at_ms"].as_u64())
        && theirs < ours
    {
        store["at_ms"] = theirs.into();
    }
}

fn run_time_ms(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| parse_iso8601_utc_ms(s).ok()))
}

fn headline(body: &Value) -> String {
    let text = [
        "title",
        "summary",
        "name",
        "content",
        "description",
        "text",
        "what",
    ]
    .iter()
    .find_map(|k| body.get(*k).and_then(Value::as_str))
    .unwrap_or("");
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = one_line.chars().take(120).collect();
    if one_line.chars().count() > 120 {
        short.push('…');
    }
    short
}

fn section(out: &mut String, title: &str, kind: &str, records: &[Record]) {
    out.push_str(&format!("## {title}\n\n"));
    let open: Vec<&Record> = records
        .iter()
        .filter(|r| crate::lifecycle_open(kind, &r.body) != Some(false))
        .collect();
    if open.is_empty() {
        out.push_str("_None._\n\n");
        return;
    }
    for r in open {
        let status = r
            .body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("open");
        let head = headline(&r.body);
        out.push_str(&format!("- `{}` [{status}]", r.id));
        if !head.is_empty() {
            out.push(' ');
            out.push_str(&head);
        }
        out.push('\n');
    }
    out.push('\n');
}

fn summary(outward: &[Record], inner: &[Record]) -> String {
    let mut out = String::from(
        "# Arc summary\n\nGenerated from the live store by `ouro-arc`; edit records, not this file.\n\n",
    );
    section(
        &mut out,
        "Open obligations (outward)",
        KIND_OBLIGATIONS,
        outward,
    );
    section(
        &mut out,
        "Open obligations (inner)",
        KIND_OBLIGATIONS_INNER,
        inner,
    );
    out
}

fn collect(store: &ArcStore) -> Result<BTreeMap<String, Content>> {
    store.read_transaction(|tx| {
        let mut files = BTreeMap::new();
        let mut lists: BTreeMap<&str, Vec<Record>> = BTreeMap::new();
        for (kind, dir) in EXPORTED_KINDS {
            let records = tx.list_records(kind)?;
            for r in &records {
                files.insert(
                    format!("{dir}/{}.json", r.id),
                    Content::Json(r.body.clone()),
                );
            }
            lists.insert(kind, records);
        }
        for case in tx.line_keys("evolution_trace_lines", "case_id")? {
            let lines = tx.lines_list("evolution_trace_lines", "case_id", &case)?;
            files.insert(
                format!("evolution/traces/{case}.jsonl"),
                Content::Lines(lines),
            );
        }
        let machine = remembered(tx)?.filter(|machine| names_a_file(machine));
        for day in tx.line_keys("flight_events", "day")? {
            if let Some(machine) = &machine {
                let events = DayEvents::read(tx, &day, machine)?;
                files.insert(
                    format!("{EVENTS}{day}.{machine}.jsonl"),
                    Content::Events(events),
                );
                continue;
            }
            let lines = tx.lines_list("flight_events", "day", &day)?;
            files.insert(format!("{EVENTS}{day}.jsonl"), Content::Lines(lines));
        }
        for (path, _id, body) in tx.generic_records()? {
            let content = match (path.ends_with(".jsonl"), body) {
                (true, Value::Array(items)) => Content::Lines(items),
                (_, body) => Content::Json(body),
            };
            files.insert(path, content);
        }
        let empty = Vec::new();
        let get = |k: &str| lists.get(k).unwrap_or(&empty);
        files.insert(
            SUMMARY_FILE.to_string(),
            Content::Text(summary(get(KIND_OBLIGATIONS), get(KIND_OBLIGATIONS_INNER))),
        );
        Ok(files)
    })
}

fn render(content: &Content) -> Result<String> {
    Ok(match content {
        Content::Json(v) => pretty_json(v)?,
        Content::Text(t) => t.clone(),
        // `DayEvents::publish` renders them.
        Content::Events(_) => String::new(),
        Content::Lines(lines) => {
            let mut s = String::new();
            for l in lines {
                s.push_str(&serde_json::to_string(l)?);
                s.push('\n');
            }
            s
        }
    })
}

fn same_on_disk(path: &Path, content: &Content, rendered: &str) -> bool {
    let Ok(existing) = std::fs::read_to_string(path) else {
        return false;
    };
    match content {
        Content::Text(_) | Content::Events(_) => existing == rendered,
        Content::Json(v) => serde_json::from_str::<Value>(&existing).is_ok_and(|e| e == *v),
        Content::Lines(lines) => {
            let parsed: std::result::Result<Vec<Value>, _> = existing
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(serde_json::from_str)
                .collect();
            parsed.is_ok_and(|e| e == *lines)
        }
    }
}

fn load_manifest(store: &ArcStore) -> BTreeMap<String, String> {
    store
        .migration_receipt(SNAPSHOT_MANIFEST_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v).ok())
        .unwrap_or_default()
}

fn save_manifest(store: &ArcStore, entries: &BTreeMap<String, String>) -> Result<()> {
    store.put_migration_receipt(SNAPSHOT_MANIFEST_KEY, &serde_json::to_value(entries)?)
}

fn prune_empty_parents(arc_root: &Path, start: Option<&Path>) {
    let mut cur = start;
    while let Some(dir) = cur {
        if dir == arc_root || !dir.starts_with(arc_root) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// Writes the deterministic snapshot of `store` into `<bundle>/arc/`.
pub fn export_snapshots(store: &ArcStore, bundle_dir: &Path) -> Result<ExportReceipt> {
    export_snapshots_with_options(store, bundle_dir, ExportOptions::default())
}

enum Published {
    /// With the hash of its bytes.
    Written(String),
    /// With the hash, when its bytes are the ones this copy would write.
    Unchanged(Option<String>),
    /// Another copy's account of a task, which got at least as far.
    Left,
    /// Other files hold all of it.
    Nothing,
}

fn publish_snapshot(
    bundle: &Path,
    path: &Path,
    content: &Content,
    last_written: Option<&str>,
) -> Result<Published> {
    let write = |content: Content, text: &str| -> Result<_> {
        if same_on_disk(path, &content, text) {
            let same = std::fs::read(path).is_ok_and(|bytes| bytes == text.as_bytes());
            return Ok(Published::Unchanged(
                same.then(|| sha256_hex(text.as_bytes())),
            ));
        }
        if let Content::Json(task) = &content
            && path
                .parent()
                .is_some_and(|p| p.ends_with("arc/scheduled-tasks"))
            && theirs_stays(path, task, text, last_written)
        {
            return Ok(Published::Left);
        }
        write_atomic(path, text.as_bytes())?;
        Ok(Published::Written(sha256_hex(text.as_bytes())))
    };
    let parse_lines = |text: &str| -> Result<Vec<Value>> {
        Ok(text
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?)
    };
    if let Content::Events(day) = content {
        return day.publish(bundle, path, |text| match text {
            "" => Ok(Published::Nothing),
            text => write(Content::Lines(parse_lines(text)?), text),
        });
    }
    let rendered = render(content)?;
    crate::with_hidden_history(&bundle.join("state"), &rendered, |hidden| {
        let content = match content {
            Content::Json(_) => Content::Json(serde_json::from_str(hidden)?),
            Content::Text(_) => Content::Text(hidden.into()),
            _ => Content::Lines(parse_lines(hidden)?),
        };
        write(content, hidden)
    })?
}

/// Whether a task's file is another copy's account that this copy has nothing to add to: this
/// copy's own is no further, or the two are different tasks and this copy's hasn't changed.
fn theirs_stays(path: &Path, mine: &Value, rendered: &str, last_written: Option<&str>) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(theirs) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    last_written != Some(sha256_hex(&bytes).as_str())
        && ScheduledTask::keeps_first(&theirs, mine)
            .unwrap_or_else(|| last_written == Some(sha256_hex(rendered.as_bytes()).as_str()))
}

/// Whether a file with this path in the bundle is a day's events in the one file that every machine
/// used to write.
pub fn is_shared_events(path: &str) -> bool {
    path.strip_prefix("arc/")
        .and_then(|path| path.strip_prefix(EVENTS))
        .and_then(|name| events_of(name.strip_suffix(".jsonl")?))
        .is_some_and(|(_, machine)| machine.is_none())
}

/// What another copy's file says of a one-time task that this copy still has to run, when it says
/// that the task ended. The file can come long before or after that copy's own word.
pub fn task_ended_elsewhere(
    store: &ArcStore,
    bundle_dir: &Path,
    known: &ScheduledTask,
) -> Option<ScheduledTask> {
    let rel = format!("{TASKS}{}.json", known.id);
    let bytes = std::fs::read(bundle_dir.join("arc").join(&rel)).ok()?;
    let theirs: Value = serde_json::from_slice(&bytes).ok()?;
    if load_manifest(store).get(&rel) == Some(&sha256_hex(&bytes)) {
        return None;
    }
    // The file has any secret in the task hidden.
    let known = serde_json::to_string(known).ok()?;
    let known = serde_json::from_str(&store.hide_chat_text(&known).ok()?).ok()?;
    let ended = ["completed", "rested", "failed", "cancelled"];
    let ended = ended.contains(&theirs["status"].as_str()?);
    (ended && ScheduledTask::keeps_first(&theirs, &known)?)
        .then(|| serde_json::from_value(theirs).ok())
        .flatten()
}

/// Writes the deterministic snapshot of `store` into `<bundle>/arc/` with explicit pruning and
/// git-sync guard options.
pub fn export_snapshots_with_options(
    store: &ArcStore,
    bundle_dir: &Path,
    options: ExportOptions,
) -> Result<ExportReceipt> {
    if options.require_state_ignored {
        assert_state_ignored(bundle_dir)?;
    }
    let arc = bundle_dir.join("arc");
    // It holds what people wrote. Closing the folder closes every file in it, those that Git
    // brings from another machine too.
    std::fs::create_dir_all(&arc).map_err(|e| io_err(&arc, e))?;
    // It may be a link to another disk. One that another account owns stays as it is.
    #[cfg(unix)]
    let _ = ouro_core::private_files::close_to_others(&arc.join("."));
    let prev_manifest = load_manifest(store);
    let mut next_manifest = BTreeMap::new();
    let files = collect(store)?;
    let mut receipt = ExportReceipt::default();
    let machine_files = machine_files(&arc.join(EVENTS));
    let mut days = BTreeSet::new();
    let mut nothing = BTreeSet::new();
    for (rel, content) in &files {
        let path: PathBuf = arc.join(rel.split('/').collect::<PathBuf>());
        let mut content = content.clone();
        merge_habit_last_run(rel, &path, &mut content);
        keep_earlier_first_due(rel, &path, &mut content);
        let own_events = matches!(content, Content::Events(_));
        if let Content::Events(events) = &mut content {
            let others = machine_files.get(&events.day).into_iter().flatten();
            events.others = others.filter(|file| **file != path).cloned().collect();
            days.insert(events.day.clone());
        }
        let last_written = prev_manifest.get(rel);
        match publish_snapshot(
            bundle_dir,
            &path,
            &content,
            last_written.map(String::as_str),
        )? {
            Published::Written(sha) => {
                receipt.written.push(rel.clone());
                if rel != SUMMARY_FILE {
                    next_manifest.insert(rel.clone(), sha);
                }
            }
            Published::Nothing => {
                nothing.insert(rel);
            }
            published => {
                receipt.unchanged.push(rel.clone());
                // Keep ownership only if we already owned this path in a prior export; untouched
                // v1 originals are never added to the prune manifest. Nobody else writes this
                // machine's own events file, so a rebuilt database owns the one it finds.
                if own_events && let Published::Unchanged(Some(sha)) = published {
                    next_manifest.insert(rel.clone(), sha);
                } else if let Some(prev_sha) = last_written {
                    let sha = match published {
                        // Another copy can have brought the very file this one would write.
                        Published::Unchanged(Some(sha)) if rel.starts_with(TASKS) => sha,
                        _ => prev_sha.clone(),
                    };
                    next_manifest.insert(rel.clone(), sha);
                }
            }
        }
    }

    if options.prune_stale {
        for (rel, prev_sha) in &prev_manifest {
            if rel == SUMMARY_FILE
                || files.contains_key(rel) && !nothing.contains(rel)
                || rel.starts_with('.')
                || rel.contains("/.")
            {
                continue;
            }
            // A day's file from before this machine had its own still holds what isn't in that.
            let day = rel
                .strip_prefix(EVENTS)
                .and_then(|name| events_of(name.strip_suffix(".jsonl")?));
            if day.is_some_and(|(day, _)| days.contains(day)) && !nothing.contains(rel) {
                next_manifest.insert(rel.clone(), prev_sha.clone());
                continue;
            }
            let path: PathBuf = arc.join(rel.split('/').collect::<PathBuf>());
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if sha256_hex(&bytes) == *prev_sha {
                        std::fs::remove_file(&path).map_err(|e| io_err(&path, e))?;
                        prune_empty_parents(&arc, path.parent());
                        receipt.removed.push(rel.clone());
                    } else {
                        receipt.skipped_modified.push(rel.clone());
                        next_manifest.insert(rel.clone(), prev_sha.clone());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(&path, e)),
            }
        }
    } else {
        // Carry forward manifest entries when not pruning so a later prune still knows ownership.
        for (rel, sha) in prev_manifest {
            next_manifest.entry(rel).or_insert(sha);
        }
    }
    if !arc.is_dir() {
        std::fs::create_dir_all(&arc).map_err(|e| io_err(&arc, e))?;
    }
    if !next_manifest.is_empty() || !receipt.removed.is_empty() {
        save_manifest(store, &next_manifest)?;
    }
    Ok(receipt)
}

#[cfg(test)]
mod chat_secret_tests {
    use super::*;

    #[test]
    fn snapshots_collected_before_custody_cannot_publish_originals_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .put_record(KIND_CARES, "synthetic", &serde_json::json!({"text":secret}))
            .unwrap();
        let collected = collect(&store).unwrap();
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        for (rel, content) in collected {
            let path = dir
                .path()
                .join("arc")
                .join(rel.split('/').collect::<PathBuf>());
            publish_snapshot(dir.path(), &path, &content, None).unwrap();
            let saved = std::fs::read(path).unwrap();
            assert!(
                !saved.windows(secret.len()).any(|v| v == secret.as_bytes()),
                "a stale snapshot restored the original"
            );
        }
    }
}

#[derive(Default)]
struct DebounceState {
    dirty: bool,
    last_dirty_ms: u64,
    dirty_gen: u64,
    last_receipt: Option<ExportReceipt>,
}

/// Debounced git-sync snapshot exporter driven by an injected `Clock` (zero wall-clock sleeps).
/// Call `mark_dirty()` after state mutations, `flush_if_due()` on ticks, and `flush_now()` on
/// clean shutdown so committed state always lands in `arc/`.
pub struct DebouncedSnapshotExporter {
    store: ArcStore,
    bundle_dir: PathBuf,
    debounce_ms: u64,
    options: ExportOptions,
    clock: Arc<dyn Clock>,
    state: Mutex<DebounceState>,
}

impl DebouncedSnapshotExporter {
    pub fn new(
        store: ArcStore,
        bundle_dir: impl Into<PathBuf>,
        debounce_ms: u64,
        options: ExportOptions,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            bundle_dir: bundle_dir.into(),
            debounce_ms,
            options,
            clock,
            state: Mutex::new(DebounceState::default()),
        }
    }

    pub fn mark_dirty(&self) {
        let now = self.clock.now_ms();
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        s.dirty = true;
        s.last_dirty_ms = now;
        s.dirty_gen = s.dirty_gen.wrapping_add(1);
    }

    pub fn is_dirty(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dirty
    }

    pub fn last_receipt(&self) -> Option<ExportReceipt> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_receipt
            .clone()
    }

    /// Exports only if dirty and at least `debounce_ms` has elapsed since the latest mutation.
    pub fn flush_if_due(&self) -> Result<Option<ExportReceipt>> {
        let gen_before = {
            let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !s.dirty {
                return Ok(None);
            }
            if self.clock.now_ms() < s.last_dirty_ms.saturating_add(self.debounce_ms) {
                return Ok(None);
            }
            s.dirty_gen
        };
        self.run_flush(gen_before)
    }

    /// Exports immediately if dirty (for clean shutdown or explicit operator export).
    pub fn flush_now(&self) -> Result<Option<ExportReceipt>> {
        let gen_before = {
            let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !s.dirty {
                return Ok(None);
            }
            s.dirty_gen
        };
        self.run_flush(gen_before)
    }

    fn run_flush(&self, gen_before: u64) -> Result<Option<ExportReceipt>> {
        let receipt = export_snapshots_with_options(&self.store, &self.bundle_dir, self.options)?;
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if s.dirty_gen == gen_before {
            s.dirty = false;
        }
        s.last_receipt = Some(receipt.clone());
        Ok(Some(receipt))
    }
}

/// Second-machine rebuild: imports the synced snapshots into `store` with the v1 importer.
pub fn rebuild_from_snapshots(bundle_dir: &Path, store: &ArcStore) -> Result<ImportReceipt> {
    import_v1_arc(bundle_dir, store)
}
