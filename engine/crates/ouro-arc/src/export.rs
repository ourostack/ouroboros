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
//! A file already on disk whose parsed content equals the record is left untouched, so a v1
//! original with the same data keeps its bytes; a changed record is rewritten atomically.

use crate::error::{Result, io_err};
use crate::import::{ImportReceipt, import_v1_arc};
use crate::store::{
    ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_CONTEXT_LOSS_SENTINEL, KIND_EPISODES,
    KIND_EVOLUTION_CASES, KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_INTENTIONS, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, KIND_PACKETS, KIND_SCHEDULED_TASKS, Record,
};
use crate::util::{pretty_json, write_atomic};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const EXPORTED_KINDS: &[(&str, &str)] = &[
    (KIND_OBLIGATIONS, "obligations"),
    (KIND_OBLIGATIONS_INNER, "obligations/inner"),
    (KIND_CARES, "cares"),
    (KIND_INTENTIONS, "intentions"),
    (KIND_COMMITMENTS, "commitments"),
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExportReceipt {
    /// Paths relative to `arc/` that were created or rewritten.
    pub written: Vec<String>,
    /// Paths already holding equal content.
    pub unchanged: Vec<String>,
}

enum Content {
    Json(Value),
    Lines(Vec<Value>),
    Text(String),
}

const CLOSED: &[&str] = &[
    "fulfilled",
    "done",
    "closed",
    "resolved",
    "completed",
    "cancelled",
    "canceled",
    "dismissed",
    "archived",
    "dropped",
];

fn is_open(body: &Value) -> bool {
    body.get("status")
        .and_then(Value::as_str)
        .is_none_or(|s| !CLOSED.contains(&s.to_ascii_lowercase().as_str()))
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

fn section(out: &mut String, title: &str, records: &[Record]) {
    out.push_str(&format!("## {title}\n\n"));
    let open: Vec<&Record> = records.iter().filter(|r| is_open(&r.body)).collect();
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

fn summary(
    outward: &[Record],
    inner: &[Record],
    cares: &[Record],
    intentions: &[Record],
) -> String {
    let mut out = String::from(
        "# Arc summary\n\nGenerated from the live store by `ouro-arc`; edit records, not this file.\n\n",
    );
    section(&mut out, "Open obligations (outward)", outward);
    section(&mut out, "Open obligations (inner)", inner);
    section(&mut out, "Open cares", cares);
    section(&mut out, "Open intentions", intentions);
    out
}

fn collect(store: &ArcStore) -> Result<BTreeMap<String, Content>> {
    store.transaction(|tx| {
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
        for day in tx.line_keys("flight_events", "day")? {
            let lines = tx.lines_list("flight_events", "day", &day)?;
            files.insert(
                format!("flight-recorder/events/{day}.jsonl"),
                Content::Lines(lines),
            );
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
            Content::Text(summary(
                get(KIND_OBLIGATIONS),
                get(KIND_OBLIGATIONS_INNER),
                get(KIND_CARES),
                get(KIND_INTENTIONS),
            )),
        );
        Ok(files)
    })
}

fn render(content: &Content) -> Result<String> {
    Ok(match content {
        Content::Json(v) => pretty_json(v)?,
        Content::Text(t) => t.clone(),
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
        Content::Text(_) => existing == rendered,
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

/// Writes the deterministic snapshot of `store` into `<bundle>/arc/`.
pub fn export_snapshots(store: &ArcStore, bundle_dir: &Path) -> Result<ExportReceipt> {
    let arc = bundle_dir.join("arc");
    let mut receipt = ExportReceipt::default();
    for (rel, content) in collect(store)? {
        let path: PathBuf = arc.join(rel.split('/').collect::<PathBuf>());
        let rendered = render(&content)?;
        if same_on_disk(&path, &content, &rendered) {
            receipt.unchanged.push(rel);
        } else {
            write_atomic(&path, rendered.as_bytes())?;
            receipt.written.push(rel);
        }
    }
    if !arc.is_dir() {
        std::fs::create_dir_all(&arc).map_err(|e| io_err(&arc, e))?;
    }
    Ok(receipt)
}

/// Second-machine rebuild: imports the synced snapshots into `store` with the v1 importer.
pub fn rebuild_from_snapshots(bundle_dir: &Path, store: &ArcStore) -> Result<ImportReceipt> {
    import_v1_arc(bundle_dir, store)
}
