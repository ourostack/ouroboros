//! Multi-file `apply_patch` tool supporting both standard unified diffs (`--- a/path`,
//! `+++ b/path`, `@@ -old,len +new,len @@`) and Codex/OpenAI `*** Begin Patch` format.
//!
//! All target paths are validated against the workspace root with [`crate::fs::contain`] and
//! every hunk is applied in memory before a single byte is written to disk, guaranteeing
//! all-or-nothing atomicity on validation or context-match failure.

use crate::diagnose;
use crate::fs::{Access, Place, ask_if_every_agent, reach, same_name_hint};
use crate::plain;
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::Permissions;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

impl FileChangeKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchedFile {
    pub kind: FileChangeKind,
    pub path: String,
    pub moved_from: Option<String>,
    pub hunks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSummary {
    pub hunks_applied: usize,
    pub files: Vec<TouchedFile>,
}

impl PatchSummary {
    pub fn render(&self) -> String {
        let mut out = format!(
            "applied {} hunk(s) across {} file(s)",
            self.hunks_applied,
            self.files.len()
        );
        for f in &self.files {
            out.push('\n');
            if let Some(from) = &f.moved_from {
                out.push_str(&format!("  {} {} -> {}", f.kind.tag(), from, f.path));
            } else {
                out.push_str(&format!("  {} {}", f.kind.tag(), f.path));
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hunk {
    old_start: Option<usize>,
    anchor: Option<String>,
    eof_anchor: bool,
    lines: Vec<HunkLine>,
    no_newline_old: bool,
    no_newline_new: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileOp {
    Add {
        path: String,
        lines: Vec<String>,
        trailing_newline: bool,
        hunk_count: usize,
    },
    Delete {
        path: String,
        hunks: Vec<Hunk>,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}

#[derive(Debug, Clone)]
enum StagedContent {
    Present(String),
    Deleted(Option<String>),
}

/// A file as it was before the patch: its bytes and its mode.
type Original = (Vec<u8>, Permissions);

pub struct PatchTools {
    place: Place,
}

impl PatchTools {
    pub fn new(place: impl Into<Place>) -> Self {
        Self {
            place: place.into(),
        }
    }

    /// Parses, validates, and atomically applies a multi-file patch to the workspace.
    /// If a path is out of `ctx`'s reach or any hunk fails to match, zero files are modified.
    pub fn apply(&self, patch_text: &str, ctx: &ToolContext) -> Result<PatchSummary, String> {
        let ops = parse_patch(patch_text)?;
        if ops.is_empty() {
            return Err("patch contains no file operations".into());
        }

        let canonical_root = self.place.root(ctx.trust)?;

        // Phase 1: Validate every path, read existing files, and compute final file states in
        // memory without touching disk.
        let mut staged: BTreeMap<PathBuf, StagedContent> = BTreeMap::new();
        // The mode each file takes from the one that was moved there; `None` for one that was added.
        let mut modes: BTreeMap<PathBuf, Option<Permissions>> = BTreeMap::new();
        let mut summary_files: Vec<TouchedFile> = Vec::new();
        let mut total_hunks: usize = 0;

        for op in &ops {
            match op {
                FileOp::Add {
                    path,
                    lines,
                    trailing_newline,
                    hunk_count,
                } => {
                    let target = self.contain_file(&canonical_root, path, ctx)?;
                    if current_state(&staged, &target, ctx.trust)?.is_some() {
                        return Err(format!(
                            "patch failed at `{path}`: cannot add file that already exists; change it with hunks against its current text, or replace it whole with write_file"
                        ));
                    }
                    let content = join_lines(lines, *trailing_newline, "\n");
                    let previous = match staged.get(&target) {
                        Some(StagedContent::Deleted(old)) => old.as_deref(),
                        _ => None,
                    };
                    let content = self.place.for_write(&target, content, previous)?;
                    staged.insert(target.clone(), StagedContent::Present(content));
                    let hunks = (*hunk_count).max(1);
                    total_hunks += hunks;
                    modes.insert(target.clone(), None);
                    summary_files.push(TouchedFile {
                        kind: FileChangeKind::Added,
                        path: rel_path(&canonical_root, &target),
                        moved_from: None,
                        hunks,
                    });
                }
                FileOp::Delete { path, hunks } => {
                    let target = self.contain_file(&canonical_root, path, ctx)?;
                    let Some(existing) = current_state(&staged, &target, ctx.trust)? else {
                        return Err(format!(
                            "patch failed at `{path}`: cannot delete file that does not exist{}",
                            self.missing_hint(&staged, &target, path, ctx)
                        ));
                    };
                    if !hunks.is_empty() {
                        let remaining = apply_hunks(path, &existing, hunks)?;
                        if !remaining.is_empty() {
                            return Err(format!(
                                "patch failed at `{path}`: delete hunks did not remove the entire file"
                            ));
                        }
                    }
                    let replaced = self.place.is_habit(&target).then_some(existing);
                    staged.insert(target.clone(), StagedContent::Deleted(replaced));
                    let applied = hunks.len().max(1);
                    total_hunks += applied;
                    summary_files.push(TouchedFile {
                        kind: FileChangeKind::Deleted,
                        path: rel_path(&canonical_root, &target),
                        moved_from: None,
                        hunks: applied,
                    });
                }
                FileOp::Update {
                    path,
                    move_to,
                    hunks,
                } => {
                    let src = self.contain_file(&canonical_root, path, ctx)?;
                    let dst = match move_to {
                        Some(new_path) => self.contain_file(&canonical_root, new_path, ctx)?,
                        None => src.clone(),
                    };
                    let Some(existing) = current_state(&staged, &src, ctx.trust)? else {
                        return Err(format!(
                            "patch failed at `{path}`: target file does not exist{}",
                            self.missing_hint(&staged, &src, path, ctx)
                        ));
                    };
                    if dst != src && current_state(&staged, &dst, ctx.trust)?.is_some() {
                        return Err(format!(
                            "patch failed at `{path}`: move destination `{}` already exists",
                            move_to.as_deref().unwrap_or_default()
                        ));
                    }
                    let updated = if hunks.is_empty() {
                        existing.clone()
                    } else {
                        apply_hunks(path, &existing, hunks)?
                    };
                    // A draft moved in is a new habit, whatever it says about its origin.
                    let previous = self.place.is_habit(&src).then_some(existing.as_str());
                    let updated = self.place.for_write(&dst, updated, previous)?;
                    if dst != src {
                        staged.insert(src.clone(), StagedContent::Deleted(None));
                        staged.insert(dst.clone(), StagedContent::Present(updated));
                        let applied = hunks.len().max(1);
                        total_hunks += applied;
                        summary_files.push(TouchedFile {
                            kind: FileChangeKind::Renamed,
                            path: rel_path(&canonical_root, &dst),
                            moved_from: Some(rel_path(&canonical_root, &src)),
                            hunks: applied,
                        });
                        // A moved file keeps its mode, so a private one stays private. One that
                        // comes from elsewhere becomes private among an agent's own files.
                        let mut mode = match modes.remove(&src) {
                            Some(mode) => mode,
                            None => {
                                let held = plain::read_with_mode(&src, ctx.trust);
                                Some(held.map_err(|e| e.to_string())?.1)
                            }
                        };
                        if let Some(mode) = &mut mode
                            && self.place.is_shareable(&src)
                            && !self.place.is_shareable(&dst)
                        {
                            plain::close(mode);
                        }
                        modes.insert(dst, mode);
                    } else {
                        staged.insert(src.clone(), StagedContent::Present(updated));
                        total_hunks += hunks.len();
                        summary_files.push(TouchedFile {
                            kind: FileChangeKind::Modified,
                            path: rel_path(&canonical_root, &src),
                            moved_from: None,
                            hunks: hunks.len(),
                        });
                    }
                }
            }
        }

        // Phase 2: Commit staged writes and deletes with rollback on I/O failure.
        let mut backups: Vec<(PathBuf, Option<Original>)> = Vec::with_capacity(staged.len());
        let mut created_dirs: Vec<PathBuf> = Vec::new();
        for path in staged.keys() {
            let prev = match plain::read_with_mode(path, ctx.trust) {
                Ok(held) => Some(held),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    return Err(format!(
                        "cannot read `{}` before committing patch: {e}",
                        rel_path(&canonical_root, path)
                    ));
                }
            };
            backups.push((path.clone(), prev));
        }

        let mut committed: usize = 0;
        let commit_err: Option<String> = (|| {
            for (path, state) in &staged {
                match state {
                    StagedContent::Present(content) => {
                        if let Some(parent) = path.parent() {
                            record_missing_dirs(&canonical_root, parent, &mut created_dirs);
                        }
                        let mode = modes.get(path).and_then(Option::as_ref);
                        let bytes = content.as_bytes();
                        if let Err(e) = self.place.replace(path, ctx.trust, bytes, mode) {
                            return Some(format!(
                                "cannot write `{}`: {e}",
                                rel_path(&canonical_root, path)
                            ));
                        }
                    }
                    StagedContent::Deleted(_) => {
                        if let Err(e) = plain::remove(path, ctx.trust, false)
                            && e.kind() != std::io::ErrorKind::NotFound
                        {
                            return Some(format!(
                                "cannot delete `{}`: {e}",
                                rel_path(&canonical_root, path)
                            ));
                        }
                    }
                }
                committed += 1;
            }
            None
        })();

        if let Some(err) = commit_err {
            for (path, prev) in backups.into_iter().take(committed).rev() {
                match prev {
                    Some((bytes, mode)) => {
                        let restore = || self.place.replace(&path, ctx.trust, &bytes, Some(&mode));
                        // A read-only file the patch moved here can't be written over.
                        if restore().is_err() {
                            let _ = plain::remove(&path, ctx.trust, false);
                            let _ = restore();
                        }
                    }
                    None => {
                        let _ = plain::remove(&path, ctx.trust, false);
                    }
                }
            }
            for dir in created_dirs.into_iter().rev() {
                let _ = plain::remove(&dir, ctx.trust, true);
            }
            return Err(format!("patch commit aborted and rolled back: {err}"));
        }

        Ok(PatchSummary {
            hunks_applied: total_hunks,
            files: summary_files,
        })
    }

    /// Why a file the patch changes is missing: an earlier operation in the same patch removed
    /// it, or it is not there at all and files with its name may be.
    fn missing_hint(
        &self,
        staged: &BTreeMap<PathBuf, StagedContent>,
        target: &Path,
        requested: &str,
        ctx: &ToolContext,
    ) -> String {
        if matches!(staged.get(target), Some(StagedContent::Deleted(_))) {
            " (an earlier operation in this patch deletes or moves it)".into()
        } else {
            same_name_hint(&self.place, ctx, requested)
        }
    }

    fn contain_file(
        &self,
        canonical_root: &Path,
        requested: &str,
        ctx: &ToolContext,
    ) -> Result<PathBuf, String> {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return Err("patch contains an empty file path".into());
        }
        let contained = reach(&self.place, trimmed, ctx, Access::Write)?;
        if contained == canonical_root {
            return Err(format!("`{trimmed}` resolves to the workspace root itself"));
        }
        if let Ok(meta) = std::fs::symlink_metadata(&contained)
            && meta.file_type().is_dir()
        {
            return Err(format!("`{trimmed}` is a directory, not a file"));
        }
        Ok(contained)
    }
}

fn record_missing_dirs(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let mut missing = Vec::new();
    let mut cur = dir.to_path_buf();
    while cur != root && !cur.exists() {
        missing.push(cur.clone());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
    for d in missing.into_iter().rev() {
        if !out.contains(&d) {
            out.push(d);
        }
    }
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn current_state(
    staged: &BTreeMap<PathBuf, StagedContent>,
    path: &Path,
    trust: Trust,
) -> Result<Option<String>, String> {
    if let Some(state) = staged.get(path) {
        return Ok(match state {
            StagedContent::Present(text) => Some(text.clone()),
            StagedContent::Deleted(_) => None,
        });
    }
    match std::fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(format!("`{}` is not a regular file", path.display()));
            }
            let bytes = plain::read(path, trust).map_err(|e| e.to_string())?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("`{}` is not UTF-8 text", path.display()))?;
            Ok(Some(text))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn split_content(text: &str) -> (Vec<String>, bool, &'static str) {
    if text.is_empty() {
        return (Vec::new(), false, "\n");
    }
    let line_ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = text.ends_with('\n');
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let lines = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    (lines, trailing_newline, line_ending)
}

fn join_lines(lines: &[String], trailing_newline: bool, line_ending: &str) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join(line_ending);
    if trailing_newline {
        out.push_str(line_ending);
    }
    out
}

fn matches_at(file_lines: &[String], start: usize, expected: &[&str]) -> bool {
    if start + expected.len() > file_lines.len() {
        return false;
    }
    file_lines[start..start + expected.len()]
        .iter()
        .zip(expected.iter())
        .all(|(a, b)| a.as_str() == *b)
}

fn find_matches(file_lines: &[String], start_from: usize, expected: &[&str]) -> Vec<usize> {
    if expected.is_empty() || expected.len() > file_lines.len() {
        return Vec::new();
    }
    let last = file_lines.len() - expected.len();
    let mut hits = Vec::new();
    for i in start_from..=last {
        if matches_at(file_lines, i, expected) {
            hits.push(i);
        }
    }
    hits
}

/// The file's lines as they are on disk. Nothing is written when a patch fails, so a failed
/// hunk is explained against these: they carry the line numbers a fresh read_file shows.
fn on_disk_lines(original: &str) -> Vec<String> {
    split_content(original).0
}

/// Where a hunk that fits more than one place sits in the file on disk.
fn where_on_disk(original: &str, old_lines: &[&str]) -> String {
    let starts: Vec<usize> = diagnose::block_positions(&on_disk_lines(original), old_lines)
        .into_iter()
        .map(|s| s + 1)
        .collect();
    match starts.len() {
        0 => "an earlier hunk in this patch made those places".into(),
        1 => format!(
            "on disk it starts at line {} only, but an earlier hunk in this patch adds another place",
            starts[0]
        ),
        _ => format!("it starts at lines {}", diagnose::line_list(&starts)),
    }
}

/// Why a hunk's context and removed lines fit nowhere in the file: the closest lines and what
/// differs, an earlier hunk of the same patch that changed them, or a misplaced end-of-file mark.
fn miss_detail(original: &str, hunk: &Hunk, old_lines: &[&str], new_lines: &[&str]) -> String {
    let on_disk = on_disk_lines(original);
    let file: Vec<&str> = on_disk.iter().map(String::as_str).collect();
    if let Some(&at) = diagnose::block_positions(&file, old_lines).last() {
        let span = diagnose::lines_span(at + 1, at + old_lines.len());
        return if hunk.eof_anchor && at + old_lines.len() < file.len() {
            format!(
                "The hunk's lines are at {span}, but `*** End of File` says they end the file, which has {} lines; drop that marker to patch them where they are.",
                file.len()
            )
        } else {
            format!(
                "The hunk's lines are at {span} of the file, but an earlier hunk in this patch changes them; merge the two hunks into one."
            )
        };
    }
    let expected = hunk
        .old_start
        .filter(|_| !hunk.eof_anchor)
        .map(|s| s.saturating_sub(1));
    diagnose::hunk_miss(
        &file,
        old_lines,
        new_lines,
        expected,
        hunk.anchor.as_deref(),
    )
}

fn apply_hunks(display_path: &str, original: &str, hunks: &[Hunk]) -> Result<String, String> {
    let (mut lines, mut trailing_newline, line_ending) = split_content(original);
    let mut delta: isize = 0;
    let mut cursor: usize = 0;

    for (idx, hunk) in hunks.iter().enumerate() {
        let hunk_num = idx + 1;
        let old_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Remove(s) => Some(s.as_str()),
                HunkLine::Add(_) => None,
            })
            .collect();
        let new_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Add(s) => Some(s.as_str()),
                HunkLine::Remove(_) => None,
            })
            .collect();

        let old_file_len = lines.len();
        let pos = if old_lines.is_empty() {
            match hunk.old_start {
                Some(0) => 0,
                Some(s) => {
                    let target = (s.saturating_sub(1) as isize + delta).max(0) as usize;
                    target.min(lines.len())
                }
                None => lines.len(),
            }
        } else if let Some(old_start) = hunk.old_start {
            let expected_idx = old_start.saturating_sub(1) as isize + delta;
            if expected_idx >= 0 && matches_at(&lines, expected_idx as usize, &old_lines) {
                expected_idx as usize
            } else {
                let mut candidates = find_matches(&lines, cursor, &old_lines);
                if candidates.is_empty() {
                    candidates = find_matches(&lines, 0, &old_lines);
                }
                match candidates.len() {
                    0 => {
                        return Err(format!(
                            "patch failed at `{display_path}` hunk #{hunk_num}: expected context did not match file contents\n{}",
                            miss_detail(original, hunk, &old_lines, &new_lines)
                        ));
                    }
                    1 => candidates[0],
                    _ => {
                        let target = expected_idx.max(0) as usize;
                        candidates.sort_by_key(|p| p.abs_diff(target));
                        let best = candidates[0];
                        let second = candidates[1];
                        if best.abs_diff(target) < second.abs_diff(target) {
                            best
                        } else {
                            return Err(format!(
                                "patch failed at `{display_path}` hunk #{hunk_num}: hunk context matched {} locations and expected line {old_start} did not match; {}, so include more surrounding context or correct the `@@` line numbers",
                                candidates.len(),
                                where_on_disk(original, &old_lines)
                            ));
                        }
                    }
                }
            }
        } else if hunk.eof_anchor {
            if lines.len() >= old_lines.len()
                && matches_at(&lines, lines.len() - old_lines.len(), &old_lines)
            {
                lines.len() - old_lines.len()
            } else {
                return Err(format!(
                    "patch failed at `{display_path}` hunk #{hunk_num}: expected end-of-file context did not match\n{}",
                    miss_detail(original, hunk, &old_lines, &new_lines)
                ));
            }
        } else {
            let mut search_from = cursor;
            if let Some(anchor) = hunk.anchor.as_deref().filter(|a| !a.is_empty()) {
                let exact = lines[cursor..]
                    .iter()
                    .position(|l| l.trim() == anchor)
                    .map(|off| cursor + off);
                let found = exact.or_else(|| {
                    lines[cursor..]
                        .iter()
                        .position(|l| l.contains(anchor))
                        .map(|off| cursor + off)
                });
                if let Some(anchor_idx) = found {
                    search_from = anchor_idx;
                }
            }
            let mut candidates = find_matches(&lines, search_from, &old_lines);
            if candidates.is_empty() && search_from > cursor {
                candidates = find_matches(&lines, cursor, &old_lines);
            }
            if candidates.is_empty() && cursor > 0 {
                candidates = find_matches(&lines, 0, &old_lines);
            }
            match candidates.len() {
                0 => {
                    return Err(format!(
                        "patch failed at `{display_path}` hunk #{hunk_num}: expected context did not match file contents\n{}",
                        miss_detail(original, hunk, &old_lines, &new_lines)
                    ));
                }
                1 => candidates[0],
                n => {
                    return Err(format!(
                        "patch failed at `{display_path}` hunk #{hunk_num}: hunk context is ambiguous ({n} matches); {}, so include more surrounding context or an `@@` line naming text above the change",
                        where_on_disk(original, &old_lines)
                    ));
                }
            }
        };

        let touched_end = pos + old_lines.len() == old_file_len;
        lines.splice(
            pos..pos + old_lines.len(),
            new_lines.iter().map(|s| (*s).to_string()),
        );
        delta += new_lines.len() as isize - old_lines.len() as isize;
        cursor = pos + new_lines.len();

        if lines.is_empty() || hunk.no_newline_new {
            trailing_newline = false;
        } else if touched_end && (hunk.no_newline_old || old_file_len == 0) {
            trailing_newline = true;
        }
    }

    Ok(join_lines(&lines, trailing_newline, line_ending))
}

/// The files that `patch` writes, each with the one it was moved from. None when it can't be read,
/// for then it isn't applied.
pub fn files_written(patch: &str) -> Vec<(String, Option<String>)> {
    let ops = parse_patch(patch).unwrap_or_default().into_iter();
    ops.filter_map(|op| match op {
        FileOp::Add { path, .. } => Some((path, None)),
        FileOp::Delete { .. } => None,
        FileOp::Update { path, move_to, .. } => Some(match move_to {
            Some(to) => (to, Some(path)),
            None => (path, None),
        }),
    })
    .collect()
}

fn parse_patch(raw: &str) -> Result<Vec<FileOp>, String> {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let first_non_empty = lines
        .iter()
        .copied()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| "patch must not be empty".to_string())?;

    if first_non_empty.trim() == "*** Begin Patch" {
        parse_codex_patch(&lines)
    } else {
        parse_unified_diff(&lines)
    }
}

fn is_codex_directive(line: &str) -> bool {
    line == "*** End Patch"
        || line.starts_with("*** Add File:")
        || line.starts_with("*** Update File:")
        || line.starts_with("*** Delete File:")
}

fn parse_codex_patch(lines: &[&str]) -> Result<Vec<FileOp>, String> {
    let mut i = 0usize;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if lines.get(i).map(|l| l.trim()) != Some("*** Begin Patch") {
        return Err("expected `*** Begin Patch` header".into());
    }
    i += 1;

    let mut ops = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.trim() == "*** End Patch" {
            break;
        }
        if let Some(rest) = line.strip_prefix("*** Add File:") {
            let path = rest.trim().to_string();
            if path.is_empty() {
                return Err("`*** Add File:` requires a file path".into());
            }
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !is_codex_directive(lines[i]) {
                let l = lines[i];
                if let Some(content) = l.strip_prefix('+') {
                    body.push(content.to_string());
                } else if l.is_empty()
                    && lines
                        .get(i + 1)
                        .is_none_or(|next| is_codex_directive(next) || next.trim().is_empty())
                {
                    i += 1;
                    continue;
                } else {
                    return Err(format!(
                        "invalid line in `*** Add File: {path}` (expected `+` prefix): `{l}`"
                    ));
                }
                i += 1;
            }
            ops.push(FileOp::Add {
                path,
                lines: body,
                trailing_newline: true,
                hunk_count: 1,
            });
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            let path = rest.trim().to_string();
            if path.is_empty() {
                return Err("`*** Delete File:` requires a file path".into());
            }
            i += 1;
            ops.push(FileOp::Delete {
                path,
                hunks: Vec::new(),
            });
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            let path = rest.trim().to_string();
            if path.is_empty() {
                return Err("`*** Update File:` requires a file path".into());
            }
            i += 1;
            let mut move_to = None;
            if let Some(next) = lines.get(i).and_then(|l| l.strip_prefix("*** Move to:")) {
                let target = next.trim().to_string();
                if target.is_empty() {
                    return Err(format!("`*** Move to:` in `{path}` requires a target path"));
                }
                move_to = Some(target);
                i += 1;
            }
            let mut hunks = Vec::new();
            while i < lines.len() && !is_codex_directive(lines[i]) {
                let cur = lines[i];
                if cur.trim().is_empty() {
                    i += 1;
                    continue;
                }
                let (old_start, anchor) = if cur == "@@" {
                    i += 1;
                    (None, None)
                } else if let Some(hdr) = parse_unified_hunk_header(cur) {
                    i += 1;
                    (Some(hdr.old_start), hdr.anchor)
                } else if let Some(rest) = cur.strip_prefix("@@") {
                    i += 1;
                    let a = rest.trim();
                    (None, (!a.is_empty()).then(|| a.to_string()))
                } else if cur.starts_with(' ') || cur.starts_with('+') || cur.starts_with('-') {
                    (None, None)
                } else {
                    return Err(format!(
                        "unexpected line in `*** Update File: {path}` hunk #{}: `{cur}`",
                        hunks.len() + 1
                    ));
                };

                let mut hunk_lines = Vec::new();
                let mut eof_anchor = false;
                while i < lines.len() && !is_codex_directive(lines[i]) {
                    let l = lines[i];
                    if l.starts_with("@@") {
                        break;
                    }
                    if l.trim() == "*** End of File" {
                        eof_anchor = true;
                        i += 1;
                        break;
                    }
                    if let Some(s) = l.strip_prefix(' ') {
                        hunk_lines.push(HunkLine::Context(s.to_string()));
                    } else if let Some(s) = l.strip_prefix('-') {
                        hunk_lines.push(HunkLine::Remove(s.to_string()));
                    } else if let Some(s) = l.strip_prefix('+') {
                        hunk_lines.push(HunkLine::Add(s.to_string()));
                    } else if l.is_empty() {
                        if lines
                            .get(i + 1)
                            .is_none_or(|next| is_codex_directive(next) || next.starts_with("@@"))
                        {
                            i += 1;
                            break;
                        }
                        hunk_lines.push(HunkLine::Context(String::new()));
                    } else {
                        return Err(format!(
                            "invalid hunk line in `{path}` hunk #{}: `{l}`",
                            hunks.len() + 1
                        ));
                    }
                    i += 1;
                }
                if hunk_lines.is_empty() {
                    return Err(format!(
                        "empty hunk #{} in `*** Update File: {path}`",
                        hunks.len() + 1
                    ));
                }
                hunks.push(Hunk {
                    old_start,
                    anchor,
                    eof_anchor,
                    lines: hunk_lines,
                    no_newline_old: false,
                    no_newline_new: false,
                });
            }
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!(
                    "`*** Update File: {path}` has no hunks and no `*** Move to:` directive"
                ));
            }
            ops.push(FileOp::Update {
                path,
                move_to,
                hunks,
            });
        } else {
            return Err(format!("unexpected directive in patch: `{line}`"));
        }
    }

    Ok(ops)
}

#[derive(Debug, Clone)]
struct UnifiedHunkHeader {
    old_start: usize,
    old_count: usize,
    new_count: usize,
    anchor: Option<String>,
}

fn parse_range(token: &str, prefix: char) -> Option<(usize, usize)> {
    let rest = token.strip_prefix(prefix)?;
    if let Some((start, count)) = rest.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((rest.parse().ok()?, 1))
    }
}

fn parse_unified_hunk_header(line: &str) -> Option<UnifiedHunkHeader> {
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, after) = rest.split_once(" @@")?;
    let mut parts = ranges.split_whitespace();
    let old_tok = parts.next()?;
    let new_tok = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (old_start, old_count) = parse_range(old_tok, '-')?;
    let (_new_start, new_count) = parse_range(new_tok, '+')?;
    let tail = after.trim();
    Some(UnifiedHunkHeader {
        old_start,
        old_count,
        new_count,
        anchor: (!tail.is_empty()).then(|| tail.to_string()),
    })
}

fn clean_diff_path(raw: &str) -> String {
    let without_ts = raw.split('\t').next().unwrap_or(raw).trim();
    if without_ts.len() >= 2 && without_ts.starts_with('"') && without_ts.ends_with('"') {
        without_ts[1..without_ts.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        without_ts.to_string()
    }
}

fn parse_unified_diff(lines: &[&str]) -> Result<Vec<FileOp>, String> {
    let mut ops = Vec::new();
    let mut i = 0usize;
    let mut saw_diff_git = false;
    let mut pending_rename_from: Option<String> = None;
    let mut pending_rename_to: Option<String> = None;

    let flush_pure_rename =
        |ops: &mut Vec<FileOp>, from: &mut Option<String>, to: &mut Option<String>| {
            if let (Some(src), Some(dst)) = (from.take(), to.take()) {
                ops.push(FileOp::Update {
                    path: src,
                    move_to: Some(dst),
                    hunks: Vec::new(),
                });
            }
        };

    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            return Err("binary patches are not supported by apply_patch".into());
        }
        if line.starts_with("diff --git ") {
            flush_pure_rename(&mut ops, &mut pending_rename_from, &mut pending_rename_to);
            saw_diff_git = true;
            i += 1;
            continue;
        }
        if let Some(src) = line.strip_prefix("rename from ") {
            pending_rename_from = Some(src.trim().to_string());
            i += 1;
            continue;
        }
        if let Some(dst) = line.strip_prefix("rename to ") {
            pending_rename_to = Some(dst.trim().to_string());
            i += 1;
            continue;
        }
        if line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("new file mode ")
            || line.starts_with("similarity index ")
            || line.starts_with("dissimilarity index ")
            || line.starts_with("copy from ")
            || line.starts_with("copy to ")
        {
            i += 1;
            continue;
        }

        let Some(old_raw_rest) = line.strip_prefix("--- ") else {
            return Err(format!(
                "expected unified diff file header (`--- <path>`) or `*** Begin Patch`, got `{line}`"
            ));
        };
        let old_raw = clean_diff_path(old_raw_rest);
        i += 1;
        let Some(new_raw_rest) = lines.get(i).and_then(|l| l.strip_prefix("+++ ")) else {
            return Err(format!("expected `+++ <path>` after `--- {old_raw}`"));
        };
        let new_raw = clean_diff_path(new_raw_rest);
        i += 1;

        let is_add = old_raw == "/dev/null";
        let is_delete = new_raw == "/dev/null";
        if is_add && is_delete {
            return Err("invalid unified diff header: both `---` and `+++` are `/dev/null`".into());
        }

        let strip_ab = saw_diff_git
            || (old_raw.starts_with("a/") && (new_raw.starts_with("b/") || is_delete))
            || (is_add && new_raw.starts_with("b/"));
        let old_path = if strip_ab {
            old_raw.strip_prefix("a/").unwrap_or(&old_raw).to_string()
        } else {
            old_raw.clone()
        };
        let new_path = if strip_ab {
            new_raw.strip_prefix("b/").unwrap_or(&new_raw).to_string()
        } else {
            new_raw.clone()
        };
        let display_path = if is_add { &new_path } else { &old_path };

        let mut hunks = Vec::new();
        while i < lines.len() {
            let cur = lines[i];
            if cur.starts_with("diff --git ") || cur.starts_with("--- ") {
                break;
            }
            if cur.trim().is_empty() {
                i += 1;
                continue;
            }
            let Some(hdr) = parse_unified_hunk_header(cur) else {
                return Err(format!(
                    "expected `@@ -old,len +new,len @@` hunk header in `{display_path}` hunk #{}, got `{cur}`",
                    hunks.len() + 1
                ));
            };
            let hunk_num = hunks.len() + 1;
            i += 1;

            let mut hunk_lines = Vec::new();
            let mut old_seen = 0usize;
            let mut new_seen = 0usize;
            let mut no_newline_old = false;
            let mut no_newline_new = false;
            let mut last_kind: Option<char> = None;

            while old_seen < hdr.old_count || new_seen < hdr.new_count {
                let Some(hl) = lines.get(i).copied() else {
                    return Err(format!(
                        "unexpected end of patch in `{display_path}` hunk #{hunk_num} (expected {}/{} lines, saw {old_seen}/{new_seen})",
                        hdr.old_count, hdr.new_count
                    ));
                };
                if hl.starts_with("\\ No newline at end of file") {
                    match last_kind {
                        Some('-') => no_newline_old = true,
                        Some('+') => no_newline_new = true,
                        Some(' ') => {
                            no_newline_old = true;
                            no_newline_new = true;
                        }
                        _ => {}
                    }
                    i += 1;
                    continue;
                }
                if let Some(s) = hl.strip_prefix(' ') {
                    hunk_lines.push(HunkLine::Context(s.to_string()));
                    old_seen += 1;
                    new_seen += 1;
                    last_kind = Some(' ');
                } else if let Some(s) = hl.strip_prefix('-') {
                    hunk_lines.push(HunkLine::Remove(s.to_string()));
                    old_seen += 1;
                    last_kind = Some('-');
                } else if let Some(s) = hl.strip_prefix('+') {
                    hunk_lines.push(HunkLine::Add(s.to_string()));
                    new_seen += 1;
                    last_kind = Some('+');
                } else if hl.is_empty() {
                    hunk_lines.push(HunkLine::Context(String::new()));
                    old_seen += 1;
                    new_seen += 1;
                    last_kind = Some(' ');
                } else {
                    return Err(format!(
                        "invalid hunk line in `{display_path}` hunk #{hunk_num}: `{hl}`"
                    ));
                }
                i += 1;
            }

            if lines
                .get(i)
                .is_some_and(|l| l.starts_with("\\ No newline at end of file"))
            {
                match last_kind {
                    Some('-') => no_newline_old = true,
                    Some('+') => no_newline_new = true,
                    Some(' ') => {
                        no_newline_old = true;
                        no_newline_new = true;
                    }
                    _ => {}
                }
                i += 1;
            }

            if old_seen != hdr.old_count || new_seen != hdr.new_count {
                return Err(format!(
                    "hunk line count mismatch in `{display_path}` hunk #{hunk_num}: expected -{},+{} but saw -{old_seen},+{new_seen}",
                    hdr.old_count, hdr.new_count
                ));
            }

            hunks.push(Hunk {
                old_start: Some(hdr.old_start),
                anchor: hdr.anchor,
                eof_anchor: false,
                lines: hunk_lines,
                no_newline_old,
                no_newline_new,
            });
        }

        saw_diff_git = false;
        pending_rename_from = None;
        pending_rename_to = None;

        if is_add {
            let mut added_lines = Vec::new();
            let mut trailing_newline = true;
            for (idx, h) in hunks.iter().enumerate() {
                for l in &h.lines {
                    match l {
                        HunkLine::Add(s) => added_lines.push(s.clone()),
                        HunkLine::Context(_) | HunkLine::Remove(_) => {
                            return Err(format!(
                                "patch failed at `{new_path}` hunk #{}: new file hunk may only contain `+` lines",
                                idx + 1
                            ));
                        }
                    }
                }
                if h.no_newline_new {
                    trailing_newline = false;
                }
            }
            if added_lines.is_empty() {
                trailing_newline = false;
            }
            ops.push(FileOp::Add {
                path: new_path,
                lines: added_lines,
                trailing_newline,
                hunk_count: hunks.len().max(1),
            });
        } else if is_delete {
            ops.push(FileOp::Delete {
                path: old_path,
                hunks,
            });
        } else {
            let move_to = (new_path != old_path).then_some(new_path);
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!("file `{old_path}` has no hunks"));
            }
            ops.push(FileOp::Update {
                path: old_path,
                move_to,
                hunks,
            });
        }
    }

    flush_pure_rename(&mut ops, &mut pending_rename_from, &mut pending_rename_to);
    Ok(ops)
}

impl ToolExecutor for PatchTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            crate::fs::changes_files(ToolDescriptor::new(
                "apply_patch",
                "Apply a unified diff or a Codex Begin Patch to workspace files, creating, changing, moving or deleting them. Every hunk is checked before any file is written, so a failure changes nothing and shows the closest lines and what differs.",
                json!({
                    "type": "object",
                    "required": ["patch"],
                    "properties": {
                        "patch": {
                            "type": "string",
                            "description": "Multi-file patch text in standard unified diff (`--- a/path` / `+++ b/path` / `@@ ... @@`) or Codex `*** Begin Patch` format."
                        }
                    }
                }),
            )
            .with_effect(Effect::Write, false)),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "apply_patch" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        if let Err(why) = ctx.needs_friend("apply_patch") {
            return ToolOutcome::error(why);
        }
        let Some(patch) = call.input.get("patch").and_then(Value::as_str) else {
            return ToolOutcome::error("`patch` (string) is required");
        };
        match self.apply(patch, ctx) {
            Ok(summary) => {
                let kept = summary.files.iter();
                let written: Vec<PathBuf> = kept
                    .filter(|f| f.kind != FileChangeKind::Deleted)
                    .map(|f| self.place.root.join(&f.path))
                    .collect();
                let written = written.iter().map(PathBuf::as_path);
                ToolOutcome::ok(ask_if_every_agent(summary.render(), written))
            }
            Err(e) => ToolOutcome::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::Trust;

    fn ctx(trust: Trust) -> ToolContext {
        ToolContext {
            bundle_id: "test".into(),
            session_id: "s".into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        }
    }

    fn exec_patch(tools: &PatchTools, patch: &str, trust: Trust) -> ToolOutcome {
        tools.execute(
            &ToolCall {
                id: "p1".into(),
                name: "apply_patch".into(),
                input: json!({ "patch": patch }),
            },
            &ctx(trust),
        )
    }

    #[test]
    fn unified_diff_multi_file_add_modify_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "fn one() -> i32 {\n    1\n}\n\nfn two() -> i32 {\n    2\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/old.rs"), "pub const OLD: i32 = 0;\n").unwrap();

        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 fn one() -> i32 {
-    1
+    10
 }
@@ -5,3 +5,4 @@
 fn two() -> i32 {
-    2
+    20
+    // updated
 }
diff --git a/src/new.rs b/src/new.rs
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,3 @@
+pub fn greet() -> &'static str {
+    \"hi\"
+}
diff --git a/src/old.rs b/src/old.rs
--- a/src/old.rs
+++ /dev/null
@@ -1,1 +0,0 @@
-pub const OLD: i32 = 0;
";
        let tools = PatchTools::new(dir.path());
        let out = exec_patch(&tools, diff, Trust::Own);
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .starts_with("applied 4 hunk(s) across 3 file(s)"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(),
            "fn one() -> i32 {\n    10\n}\n\nfn two() -> i32 {\n    20\n    // updated\n}\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/new.rs")).unwrap(),
            "pub fn greet() -> &'static str {\n    \"hi\"\n}\n"
        );
        assert!(!dir.path().join("src/old.rs").exists());
    }

    #[test]
    fn codex_begin_patch_add_update_move_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("pkg")).unwrap();
        std::fs::write(dir.path().join("pkg/a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        std::fs::write(dir.path().join("pkg/dead.txt"), "bye\n").unwrap();

        let patch = "\
*** Begin Patch
*** Update File: pkg/a.txt
*** Move to: pkg/renamed.txt
@@
 alpha
-beta
+BETA
 gamma
*** Add File: pkg/created.txt
+hello
+world
*** Delete File: pkg/dead.txt
*** End Patch
";
        let tools = PatchTools::new(dir.path());
        let out = exec_patch(&tools, patch, Trust::Family);
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .starts_with("applied 3 hunk(s) across 3 file(s)"),
            "{}",
            out.content
        );
        assert!(!dir.path().join("pkg/a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("pkg/renamed.txt")).unwrap(),
            "alpha\nBETA\ngamma\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("pkg/created.txt")).unwrap(),
            "hello\nworld\n"
        );
        assert!(!dir.path().join("pkg/dead.txt").exists());
    }

    #[test]
    fn atomic_rollback_leaves_zero_files_modified_when_later_hunk_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.path().join("second.txt"), "1\n2\n3\n4\n5\n6\n").unwrap();

        // File 1 succeeds, file 2 hunk #1 succeeds, file 2 hunk #2 succeeds, file 2 hunk #3 fails!
        let diff = "\
--- a/first.txt
+++ b/first.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c
--- a/second.txt
+++ b/second.txt
@@ -1,2 +1,2 @@
-1
+ONE
 2
@@ -3,2 +3,2 @@
-3
+THREE
 4
@@ -5,2 +5,2 @@
-WRONG_CONTEXT
+FIVE
 6
";
        let tools = PatchTools::new(dir.path());
        let out = exec_patch(&tools, diff, Trust::Own);
        assert!(out.is_error, "expected hunk #3 failure");
        assert!(
            out.content.contains("second.txt") && out.content.contains("hunk #3"),
            "error should name exact file & hunk: {}",
            out.content
        );
        // Zero bytes written to either file!
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first.txt")).unwrap(),
            "a\nb\nc\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("second.txt")).unwrap(),
            "1\n2\n3\n4\n5\n6\n"
        );
    }

    #[test]
    fn rejects_workspace_escape_and_symlink_traversal_before_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("good.txt"), "before\n").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "keep\n").unwrap();

        let escape_patch = "\
*** Begin Patch
*** Update File: good.txt
@@
-before
+after
*** Add File: ../escaped.txt
+pwned
*** End Patch
";
        let tools = PatchTools::new(dir.path());
        let out = exec_patch(&tools, escape_patch, Trust::Own);
        assert!(out.is_error);
        assert!(out.content.contains("outside"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("good.txt")).unwrap(),
            "before\n"
        );
        assert!(!outside.path().join("escaped.txt").exists());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            let sym_patch = "\
*** Begin Patch
*** Update File: link/secret.txt
@@
-keep
+hacked
*** End Patch
";
            let sym_out = exec_patch(&tools, sym_patch, Trust::Own);
            assert!(sym_out.is_error);
            assert!(sym_out.content.contains("outside"), "{}", sym_out.content);
            assert_eq!(
                std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
                "keep\n"
            );
        }
    }

    #[test]
    fn enforces_friend_trust_minimum_and_declares_write_effect() {
        let dir = tempfile::tempdir().unwrap();
        let tools = PatchTools::new(dir.path());
        let desc = &tools.descriptors()[0];
        assert_eq!(desc.name, "apply_patch");
        assert_eq!(desc.effect, Effect::Write);

        let patch = "*** Begin Patch\n*** Add File: ok.txt\n+hi\n*** End Patch\n";
        for low in [Trust::Stranger, Trust::Acquaintance] {
            let out = exec_patch(&tools, patch, low);
            assert!(out.is_error);
            assert!(out.content.contains("Friend or Family"), "{}", out.content);
            assert!(!dir.path().join("ok.txt").exists());
        }
    }

    #[test]
    fn unified_diff_handles_triple_dash_removed_lines_and_no_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("doc.md"), "top\n-- old\nend").unwrap();

        let diff = "\
--- a/doc.md
+++ b/doc.md
@@ -1,3 +1,3 @@
 top
--- old
+-- new
 end
\\ No newline at end of file
";
        let tools = PatchTools::new(dir.path());
        let out = exec_patch(&tools, diff, Trust::Own);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("doc.md")).unwrap(),
            "top\n-- new\nend"
        );
    }
}
