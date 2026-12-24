//! A lesson that was already written down once and didn't hold.
//!
//! When an agent writes a correction into its own notes, [`again`] looks for the same lesson in
//! what it, its desks and the Family agents whose boards it has already keep. If it is there,
//! writing it a second time won't make it hold, so the turn asks what code still allows it. The
//! write has already happened; this is information for the next step.

use super::related::{Desk, split};
use ouro_core::redact::SecretRedactor;
use ouro_core::{ContentBlock, Message};
use ouro_mind::bundle::desk_roots;
use ouro_mind::prompt::neutralize_turn_context_tags;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How alike two lessons are when they are the same one, from 0 to 1. Chosen by this lane's agent
/// on 2026-12-22 from the 104 corrections in one agent's December diary, each held against the
/// lessons before it and read by eye: all eight pairs above this were the same lesson, below it
/// they were mixed. Fairly sure; it only decides what is shown.
const SAME: f64 = 0.25;

/// A lesson and whose record it is in.
struct Lesson {
    whose: String,
    text: String,
    words: HashSet<String>,
}

/// The lines of `text` long enough to hold a lesson.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with(['#', '|']) && l.split_whitespace().count() > 5)
}

/// Whether a line of a diary, which holds everything else too, is about a lesson.
fn corrects(line: &str) -> bool {
    split(line).any(|w| {
        matches!(
            w.as_str(),
            "lesson" | "lessons" | "corrected" | "correction"
        )
    })
}

/// Where the agent keeps its own lessons.
pub(super) fn file(bundle_root: &Path) -> PathBuf {
    bundle_root.join("psyche/TACIT.md")
}

/// The lessons the agent keeps with its psyche, which its Family peers get with its board.
pub(super) fn own(bundle_root: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file(bundle_root)).unwrap_or_default();
    lines(&text).map(str::to_string).collect()
}

/// Every lesson on record here, the agent's own and its desks', then its peers'.
fn record(bundle_root: &Path, peers: &[(String, Vec<String>)]) -> Vec<Lesson> {
    let lesson = |whose: &str, text: &str| Lesson {
        whose: whose.into(),
        text: text.into(),
        words: split(text).collect(),
    };
    let mut record: Vec<Lesson> = own(bundle_root)
        .iter()
        .map(|text| lesson("your TACIT.md", text))
        .collect();
    for (_, root) in desk_roots(bundle_root) {
        let shelf = std::fs::read_to_string(root.join("LESSONS.md")).unwrap_or_default();
        record.extend(lines(&shelf).map(|l| lesson("your desk's LESSONS.md", l)));
        let days = std::fs::read_dir(root.join("_record/diary"));
        for day in days.into_iter().flatten().flatten() {
            let text = std::fs::read_to_string(day.path()).unwrap_or_default();
            let whose = format!("your diary, {}", day.file_name().to_string_lossy());
            record.extend(
                lines(&text)
                    .filter(|l| corrects(l))
                    .map(|l| lesson(&whose, l)),
            );
        }
    }
    for (who, lessons) in peers {
        let whose = format!("{who}'s lessons");
        record.extend(lessons.iter().map(|l| lesson(&whose, l)));
    }
    record
}

/// The lines a tool call wrote into the agent's notes as lessons.
fn written<'a>(name: &str, input: &'a Value) -> Vec<&'a str> {
    let text = |field: &str| input[field].as_str().unwrap_or_default();
    let shelf = ["TACIT.md", "LESSONS.md"]
        .iter()
        .any(|file| text("path").ends_with(file));
    match name {
        "write_file" | "append_file" if shelf => lines(text("content")).collect(),
        "edit_file" if shelf => lines(text("new")).collect(),
        "desk_record_write" => lines(text("text")).filter(|l| corrects(l)).collect(),
        _ => Vec::new(),
    }
}

/// The lesson on record that the last step wrote down again, for the turn's next step. A line this
/// chat wrote itself is that same writing, not an earlier one.
pub(super) fn again(desk: &Desk, history: &[Message], redactor: &SecretRedactor) -> Option<String> {
    let uses = |message: &Message| -> Vec<(String, Value)> {
        let uses = message.content.iter().filter_map(|b| match b {
            ContentBlock::ToolUse { name, input, .. } => Some((name.clone(), input.clone())),
            _ => None,
        });
        uses.collect()
    };
    let last: Vec<_> = history.iter().rev().take(2).flat_map(uses).collect();
    let new: Vec<&str> = last.iter().flat_map(|(n, i)| written(n, i)).collect();
    if new.is_empty() {
        return None;
    }
    let mut mine = String::new();
    for (_, input) in history.iter().flat_map(uses) {
        for text in input.as_object().into_iter().flat_map(|o| o.values()) {
            mine.push_str(text.as_str().unwrap_or_default());
            mine.push('\n');
        }
    }
    let record = record(&desk.bundle_root, &desk.taught);
    let mut used_by: HashMap<&str, usize> = HashMap::new();
    for word in record.iter().flat_map(|l| &l.words) {
        *used_by.entry(word).or_default() += 1;
    }
    let count = record.len() as f64;
    // A word every lesson uses says nothing about which one is meant.
    let worth = |word: &str| (count / used_by.get(word).copied().unwrap_or(1) as f64).ln();
    let size = |words: &HashSet<String>| words.iter().map(|w| worth(w).powi(2)).sum::<f64>();
    let new: Vec<HashSet<String>> = new.into_iter().map(|l| split(l).collect()).collect();
    let alike = |old: &Lesson| {
        let pairs = new.iter().map(|new| {
            let shared: f64 = new.intersection(&old.words).map(|w| worth(w).powi(2)).sum();
            shared / (size(new) * size(&old.words)).sqrt().max(1.0)
        });
        pairs.fold(0.0, f64::max)
    };
    let (_, old) = record
        .iter()
        .filter(|old| !mine.contains(&old.text))
        .map(|old| (alike(old), old))
        .filter(|(alike, _)| *alike >= SAME)
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    let clean = |text: &str| neutralize_turn_context_tags(&redactor.redact(text)).into_owned();
    Some(format!(
        "this lesson was already written down, in {}, and it didn't stick: \"{}\". What code still \
         allows it? A fix there holds for every agent; another note won't.",
        clean(&old.whose),
        clean(old.text.trim_start_matches("- "))
    ))
}
