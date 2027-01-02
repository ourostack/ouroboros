//! Syncs `<bundle>/habits/*.md` habit definitions into SQLite's `habits` table.
//!
//! Live bundles frequently contain operational artifacts inside `habits/` alongside real habit
//! definitions (`.log`, `.sh`, `*-ledger.md`, `*-receipts.md`, `README.md`). Only real habit
//! markdown definitions with YAML frontmatter are synced; operational files are skipped cleanly.

use crate::error::{Result, io_err};
use crate::store::{ArcStore, KIND_HABITS, Target};
use crate::util::{sha256_hex, to_i64, validate_id};
use ouro_core::{OsRng, random_hex};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

/// Parsed habit definition ready to sync into `ouro.db`'s `habits` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HabitInput {
    pub file: String,
    pub title: String,
    pub cadence: Option<String>,
    pub last_run: Option<String>,
    pub status: Option<String>,
    pub frontmatter: BTreeMap<String, String>,
    pub body: String,
}

/// Historical context only, never a delivery target or a source of trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HabitOrigin {
    Requested {
        by: String,
        chat: String,
        at_ms: u64,
    },
    #[serde(rename = "self")]
    SelfMade,
}

pub const HABIT_ORIGIN: &str = "habit_origin";
const ORIGIN: &str = HABIT_ORIGIN;

impl HabitOrigin {
    pub fn from_record(body: &Value) -> Option<Self> {
        let origin = serde_json::from_str(body["frontmatter"][ORIGIN].as_str()?).ok()?;
        match &origin {
            Self::Requested { by, chat, .. } if by.trim().is_empty() || chat.trim().is_empty() => {
                None
            }
            _ => Some(origin),
        }
    }
}

/// Summary of syncing bundle habit markdown files into SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HabitSyncReceipt {
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub skipped: Vec<String>,
}

/// Returns `true` when `file` is an operational artifact (`.log`, `.sh`, `*-ledger.md`,
/// `*-receipts.md`, `README.md`, dotfiles, non-markdown) rather than a habit definition.
pub fn is_operational_habit_file(file: &str) -> bool {
    if file.is_empty() || file.starts_with('.') {
        return true;
    }
    let lower = file.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".md") else {
        return true;
    };
    if stem.is_empty() {
        return true;
    }
    if matches!(
        stem,
        "readme" | "ledger" | "receipts" | "receipt" | "changelog" | "index"
    ) {
        return true;
    }
    [
        "-ledger",
        "_ledger",
        "-receipts",
        "_receipts",
        "-receipt",
        "_receipt",
        "-log",
        "_log",
    ]
    .iter()
    .any(|suffix| stem.ends_with(suffix))
}

/// Returns `true` only for real habit markdown definitions (non-operational filename + YAML
/// frontmatter).
pub fn is_valid_habit_definition(file: &str, frontmatter: &BTreeMap<String, String>) -> bool {
    !is_operational_habit_file(file) && !frontmatter.is_empty()
}

fn stem_id(file: &str) -> Option<&str> {
    if file.len() <= 3 {
        return None;
    }
    let split = file.len() - 3;
    if file.is_char_boundary(split) && file[split..].eq_ignore_ascii_case(".md") {
        Some(&file[..split])
    } else {
        None
    }
}

fn unquote(key: &str, s: &str) -> String {
    let s = s.trim();
    if key == "pause_reason"
        && let Ok(reason) = serde_json::from_str::<String>(s)
    {
        return reason;
    }
    for q in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

fn frontmatter(text: &str) -> Option<(&str, &str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.strip_prefix('\u{feff}').unwrap_or(first).trim_end() != "---" {
        return None;
    }
    let mut consumed = first.len();
    for line in lines {
        if line.trim_end() == "---" {
            return Some((first, &text[first.len()..consumed], &text[consumed..]));
        }
        consumed += line.len();
    }
    None
}

/// A new definition gets the creating turn's origin, never one copied from a template.
/// The line has an `id` of its own, so a new habit under an old name isn't taken for the old one.
/// Replacing the file keeps its original line, including its absence in older habits.
pub fn with_habit_origin<'a>(
    text: &'a str,
    previous: Option<&str>,
    origin: Option<&HabitOrigin>,
) -> Cow<'a, str> {
    let Some((opening, head, tail)) = frontmatter(text) else {
        return Cow::Borrowed(text);
    };
    fn key(line: &str) -> Option<&str> {
        line.split_once(':')
            .map(|(k, _)| k.trim())
            .filter(|k| !k.is_empty())
    }
    let is_origin = |line: &&str| key(line) == Some(ORIGIN);
    let definition = |head: &str| head.lines().filter_map(key).any(|k| k != ORIGIN);
    let old = previous
        .and_then(frontmatter)
        .filter(|(_, head, _)| definition(head));
    let original = match old {
        Some((_, head, _)) => head.lines().rfind(is_origin).map(str::to_owned),
        None => origin.map(|o| {
            let mut line = json!(o);
            line["id"] = json!(random_hex(&OsRng, 8));
            format!("{ORIGIN}: {line}")
        }),
    };
    if head.lines().filter(is_origin).eq(original.as_deref()) {
        return Cow::Borrowed(text);
    }
    let mut kept = String::from(opening);
    for line in head.split_inclusive('\n') {
        if key(line) != Some(ORIGIN) {
            kept.push_str(line);
        }
    }
    if definition(head)
        && let Some(line) = original
    {
        kept.push_str(&line);
        kept.push_str(if opening.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        });
    }

    kept.push_str(tail);
    if kept == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(kept)
    }
}

/// Whether `text` would replace a habit with the start of one whose header isn't closed yet. The
/// part that closes it couldn't tell whose habit it had been.
pub fn cuts_habit_header(previous: &str, text: &str) -> bool {
    let first = text.lines().next().unwrap_or_default();
    frontmatter(previous).is_some()
        && first.trim_start_matches('\u{feff}').trim_end() == "---"
        && frontmatter(text).is_none()
}

fn split_frontmatter(text: &str) -> Option<(BTreeMap<String, String>, String)> {
    let (_, head, tail) = frontmatter(text)?;
    let mut fm = BTreeMap::new();
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if !key.is_empty() {
                fm.insert(key.to_string(), unquote(key, v));
            }
        }
    }
    Some((
        fm,
        tail.split_once('\n')
            .map_or("", |(_, body)| body)
            .to_string(),
    ))
}

impl ArcStore {
    /// Idempotently syncs valid habit definitions into SQLite's `habits` table.
    ///
    /// Re-running with unchanged files performs zero writes and leaves generations untouched.
    pub fn sync_habits(&self, habits: &[HabitInput]) -> Result<HabitSyncReceipt> {
        self.transaction(|tx| {
            let target = Target::resolve(KIND_HABITS)?;
            let mut receipt = HabitSyncReceipt::default();
            for h in habits {
                if !is_valid_habit_definition(&h.file, &h.frontmatter) {
                    receipt.skipped.push(h.file.clone());
                    continue;
                }
                let Some(id) = stem_id(&h.file) else {
                    receipt.skipped.push(h.file.clone());
                    continue;
                };
                if validate_id("habit id", id).is_err() {
                    receipt.skipped.push(h.file.clone());
                    continue;
                }
                let body = json!({
                    "id": id,
                    "file": h.file,
                    "source": format!("habits/{}", h.file),
                    "title": h.title,
                    "cadence": h.cadence,
                    "lastRun": h.last_run,
                    "status": h.status,
                    "frontmatter": h.frontmatter,
                    "body": h.body,
                });
                let body_str = serde_json::to_string(&body)?;
                let sha = sha256_hex(body_str.as_bytes());
                let source_path = format!("habits/{}", h.file);
                match tx.get_raw(&target, id)? {
                    None => {
                        tx.insert_raw(&target, id, &body_str, &source_path, Some(&sha), false)?;
                        receipt.inserted += 1;
                    }
                    Some(existing) => {
                        let existing_body = serde_json::from_str::<Value>(&existing.body).ok();
                        let cancelled = |body: &Value| {
                            let status = crate::schedule::extract_habit_status(body);
                            status.eq_ignore_ascii_case("cancelled")
                                || status.eq_ignore_ascii_case("canceled")
                        };
                        // A file scan started before cancellation must not reactivate the habit.
                        // One with another origin is a new habit under the old name.
                        let ended = existing_body.as_ref().is_some_and(|old| {
                            cancelled(old)
                                && old["frontmatter"][ORIGIN] == body["frontmatter"][ORIGIN]
                        });
                        if ended && !cancelled(&body) {
                            receipt.unchanged += 1;
                            continue;
                        }
                        let same_sha = existing.source_sha.as_deref() == Some(sha.as_str());
                        let same_body = existing_body.is_some_and(|v| v == body);
                        if same_sha || same_body {
                            receipt.unchanged += 1;
                        } else {
                            let expected_gen = to_i64(existing.generation, "generation")?;
                            tx.conn().execute(
                                "UPDATE habits SET body = ?1, generation = generation + 1, \
                                 source_path = ?2, source_sha256 = ?3 \
                                 WHERE id = ?4 AND generation = ?5",
                                params![body_str, source_path, sha, id, expected_gen],
                            )?;
                            receipt.updated += 1;
                        }
                    }
                }
            }
            Ok(receipt)
        })
    }
}

/// Scans `<bundle>/habits/*.md` directly and syncs valid habit definitions into `store`.
pub fn sync_bundle_habits_dir(bundle_dir: &Path, store: &ArcStore) -> Result<HabitSyncReceipt> {
    let dir = bundle_dir.join("habits");
    if !dir.is_dir() {
        return Ok(HabitSyncReceipt::default());
    }
    let mut entries = std::fs::read_dir(&dir)
        .map_err(|e| io_err(&dir, e))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| io_err(&dir, e))?;
    entries.sort_by_key(|e| e.file_name());

    let mut inputs = Vec::new();
    let mut skipped = Vec::new();
    for entry in entries {
        let path = entry.path();
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        if is_operational_habit_file(&file) {
            skipped.push(file);
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                skipped.push(file);
                continue;
            }
        };
        let Some((fm, body)) = split_frontmatter(&text) else {
            skipped.push(file);
            continue;
        };
        let stem = stem_id(&file).unwrap_or(&file).to_string();
        let get = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| fm.get(*k))
                .cloned()
                .filter(|s| !s.is_empty())
        };
        inputs.push(HabitInput {
            file,
            title: get(&["title"]).unwrap_or(stem),
            cadence: get(&["cadence"]),
            last_run: get(&["lastRun", "last_run"]),
            status: get(&["status"]),
            frontmatter: fm,
            body,
        });
    }
    let mut receipt = store.sync_habits(&inputs)?;
    skipped.extend(receipt.skipped);
    receipt.skipped = skipped;
    Ok(receipt)
}
