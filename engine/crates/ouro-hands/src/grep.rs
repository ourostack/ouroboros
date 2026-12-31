//! `grep`: regular-expression search over the workspace's text files with ripgrep's output
//! shapes (matching lines, matching files, counts), context lines and file-name globs. Files are
//! read line by line, so a large log such as a shell call's `full_output` can be searched without
//! loading it whole.

use crate::fs::{
    Access, MAX_SCAN_BYTES, Place, bool_arg, files_under, glob_regex, not_found, reach, rel,
    str_arg, uint_arg,
};
use crate::text;
use ouro_core::{ToolContext, Trust};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Matches (or files, in the file modes) reported before the search stops.
const MAX_MATCHES: usize = 500;
/// Output bytes before the search stops.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Files bigger than this are listed instead of searched when grep walks a directory.
const MAX_WALKED_FILE_BYTES: u64 = 16 << 20;
/// Most context lines on either side of a match.
pub(crate) const MAX_CONTEXT: usize = 50;
/// Large files named in a note before the rest are only counted.
const NAMED_SKIPS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Content,
    Files,
    Count,
}

impl Mode {
    fn parse(input: &Value) -> Result<Self, String> {
        match input.get("output_mode") {
            None | Some(Value::Null) => Ok(Self::Content),
            Some(Value::String(s)) => match s.trim() {
                "" | "content" => Ok(Self::Content),
                "files_with_matches" => Ok(Self::Files),
                "count" => Ok(Self::Count),
                other => Err(format!(
                    "`output_mode` is `content` (matching lines, the default), `files_with_matches` or `count`, not `{other}`"
                )),
            },
            Some(other) => Err(format!(
                "`output_mode` is a string (`content`, `files_with_matches` or `count`), not {other}"
            )),
        }
    }
}

/// A glob over candidate files. Without a `/` it names files at any depth, as ripgrep's
/// `--glob` does; with one it matches the path from the workspace root (or from `path`).
struct NameFilter {
    glob: String,
    re: Regex,
    by_name: bool,
}

impl NameFilter {
    fn new(glob: &str) -> Result<Self, String> {
        let trimmed = glob.trim();
        let glob = trimmed.strip_prefix("./").unwrap_or(trimmed);
        Ok(Self {
            glob: glob.to_string(),
            re: glob_regex(glob)?,
            by_name: !glob.contains('/'),
        })
    }

    fn allows(&self, from_root: &str, from_base: &str) -> bool {
        if self.by_name {
            let name = from_root.rsplit('/').next().unwrap_or(from_root);
            self.re.is_match(name)
        } else {
            self.re.is_match(from_root) || self.re.is_match(from_base)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Matches,
    Bytes,
}

/// What one pass over the candidate files found.
#[derive(Default)]
struct Scan {
    out: Vec<String>,
    bytes: usize,
    matches: usize,
    files_matched: usize,
    files_searched: usize,
    too_big: Vec<String>,
    binary: usize,
    stop: Option<Stop>,
}

impl Scan {
    /// Adds one output line unless it would pass the byte limit.
    fn emit(&mut self, line: String) -> bool {
        if !self.out.is_empty() && self.bytes + line.len() + 1 > MAX_OUTPUT_BYTES {
            self.stop = Some(Stop::Bytes);
            return false;
        }
        self.bytes += line.len() + 1;
        self.out.push(line);
        true
    }
}

struct Search<'a> {
    root: &'a Path,
    base: &'a Path,
    trust: Trust,
    explicit: bool,
    filter: Option<&'a NameFilter>,
    re: &'a Regex,
    mode: Mode,
    before: usize,
    after: usize,
}

impl Search<'_> {
    fn run(&self, files: &[PathBuf]) -> Scan {
        let mut scan = Scan::default();
        let mut grouped = false;
        for file in files {
            let from_root = rel(self.root, file);
            if let Some(filter) = self.filter
                && !filter.allows(&from_root, &rel(self.base, file))
            {
                continue;
            }
            scan.files_searched += 1;
            let Ok(meta) = std::fs::metadata(file) else {
                continue;
            };
            let limit = if self.explicit {
                MAX_SCAN_BYTES
            } else {
                MAX_WALKED_FILE_BYTES
            };
            if meta.len() > limit {
                scan.too_big.push(from_root);
                continue;
            }
            let Ok(mut reader) = text::open(file, self.trust) else {
                continue;
            };
            if text::looks_binary(&mut reader).unwrap_or(true) {
                scan.binary += 1;
                continue;
            }
            self.search_file(
                text::Lines::new(reader),
                &from_root,
                &mut scan,
                &mut grouped,
            );
            if scan.stop.is_some() {
                break;
            }
        }
        scan
    }

    fn search_file<R: std::io::BufRead>(
        &self,
        mut lines: text::Lines<R>,
        name: &str,
        scan: &mut Scan,
        grouped: &mut bool,
    ) {
        let context = self.before > 0 || self.after > 0;
        let mut pending: VecDeque<text::Line> = VecDeque::new();
        let mut after_left = 0usize;
        let mut last_shown: Option<usize> = None;
        let mut in_file = 0usize;
        while let Ok(Some(line)) = lines.next_line() {
            let Some(found) = self.re.find(&line.text) else {
                if self.mode != Mode::Content {
                    continue;
                }
                if after_left > 0 {
                    after_left -= 1;
                    last_shown = Some(line.number);
                    let (shown, _) = text::clip(&line.text, line.cut);
                    if !scan.emit(format!("{name}-{}-{shown}", line.number)) {
                        return;
                    }
                } else if self.before > 0 {
                    pending.push_back(line);
                    if pending.len() > self.before {
                        pending.pop_front();
                    }
                }
                continue;
            };
            let capped = match self.mode {
                Mode::Content => scan.matches >= MAX_MATCHES,
                Mode::Files => scan.files_matched >= MAX_MATCHES,
                Mode::Count => in_file == 0 && scan.files_matched >= MAX_MATCHES,
            };
            if capped {
                scan.stop = Some(Stop::Matches);
                return;
            }
            scan.matches += 1;
            in_file += 1;
            if in_file == 1 {
                scan.files_matched += 1;
            }
            match self.mode {
                Mode::Files => {
                    scan.emit(name.to_string());
                    return;
                }
                Mode::Count => continue,
                Mode::Content => {}
            }
            let first = pending.front().map_or(line.number, |l| l.number);
            if context
                && *grouped
                && last_shown.is_none_or(|n| first > n + 1)
                && !scan.emit("--".into())
            {
                return;
            }
            for before in pending.drain(..) {
                let (shown, _) = text::clip(&before.text, before.cut);
                if !scan.emit(format!("{name}-{}-{shown}", before.number)) {
                    return;
                }
            }
            let (shown, _) = text::clip_around(&line.text, found.start(), line.cut);
            if !scan.emit(format!("{name}:{}:{shown}", line.number)) {
                return;
            }
            *grouped = true;
            last_shown = Some(line.number);
            after_left = self.after;
        }
        if self.mode == Mode::Count && in_file > 0 {
            scan.emit(format!("{name}:{in_file}"));
        }
    }
}

fn build_regex(pattern: &str, case_insensitive: bool) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|e| {
            format!(
                "bad pattern: {e}\ngrep takes a Rust regular expression: put a backslash before any of ( ) [ ] {{ }} . * + ? | ^ $ \\ to match it literally."
            )
        })
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The `grep` tool: `place` names the workspace as configured.
pub(crate) fn grep(place: &Place, input: &Value, ctx: &ToolContext) -> Result<String, String> {
    let pattern = str_arg(input, "pattern")?;
    let case_insensitive = bool_arg(input, "case_insensitive")?;
    let re = build_regex(pattern, case_insensitive)?;
    let mode = Mode::parse(input)?;
    let context = uint_arg(input, "context_lines")?.unwrap_or(0);
    let (before, after) = match (
        uint_arg(input, "before_lines")?,
        uint_arg(input, "after_lines")?,
    ) {
        // Asking for context and then for none on either side is a model filling every field.
        (Some(0), Some(0)) => (context, context),
        (before, after) => (before.unwrap_or(context), after.unwrap_or(context)),
    };
    let (before, after) = (before.min(MAX_CONTEXT), after.min(MAX_CONTEXT));
    let canonical = place.root(ctx.trust)?;
    let requested = input.get("path").and_then(Value::as_str);
    let base = match requested {
        Some(p) => reach(place, p, ctx, Access::Read)?,
        None => canonical.clone(),
    };
    if !base.exists() {
        return Err(not_found(place, ctx.trust, requested.unwrap_or(".")));
    }
    let filter = match input.get("glob").and_then(Value::as_str) {
        Some(g) if !g.trim().is_empty() => Some(NameFilter::new(g)?),
        _ => None,
    };
    let explicit = base.is_file();
    let (files, walk_capped) = if explicit {
        (vec![base.clone()], false)
    } else {
        files_under(place, ctx.trust, &base)
    };
    let search = Search {
        root: &canonical,
        base: &base,
        trust: ctx.trust,
        explicit,
        filter: filter.as_ref(),
        re: &re,
        mode,
        before: if mode == Mode::Content { before } else { 0 },
        after: if mode == Mode::Content { after } else { 0 },
    };
    let scan = search.run(&files);
    let where_ = if base == canonical {
        "the workspace".to_string()
    } else {
        format!("`{}`", rel(&canonical, &base))
    };

    if explicit && !scan.too_big.is_empty() {
        let size = std::fs::metadata(&base).map(|m| m.len()).unwrap_or(0);
        return Err(format!(
            "{where_} is {} MiB; grep searches files up to {} MiB, so use shell (for example `grep -n`) for this one",
            size >> 20,
            MAX_SCAN_BYTES >> 20
        ));
    }

    let mut notes = Vec::new();
    if scan.out.is_empty() {
        let mut message = String::from("no matches");
        if explicit && scan.binary > 0 {
            message.push_str(&format!(
                ": {where_} is a binary file (it contains NUL bytes), and grep searches text"
            ));
        } else if scan.files_searched == 0
            && let Some(filter) = &filter
        {
            message.push_str(&format!(
                ": no file in {where_} matches glob `{}`",
                filter.glob
            ));
        } else {
            message.push_str(&format!(
                " in {}",
                plural(scan.files_searched, "file", "files")
            ));
            if !case_insensitive && let Ok(loose) = build_regex(pattern, true) {
                let retry = Search {
                    re: &loose,
                    mode: Mode::Count,
                    before: 0,
                    after: 0,
                    ..search
                };
                let found = retry.run(&files).matches;
                if found > 0 {
                    message.push_str(&format!(
                        "; with case_insensitive: true, {} would match",
                        plural(found, "line", "lines")
                    ));
                }
            }
        }
        notes.push(message);
    } else {
        match scan.stop {
            Some(Stop::Matches) => notes.push(format!(
                "[truncated at {MAX_MATCHES} results; narrow the search]"
            )),
            Some(Stop::Bytes) => notes.push(format!(
                "[stopped at the {} KiB output limit after {}; narrow with path, glob or a more specific pattern]",
                MAX_OUTPUT_BYTES / 1024,
                plural(scan.matches, "match", "matches")
            )),
            None => {}
        }
        if mode == Mode::Count {
            notes.push(format!(
                "[total: {} in {}]",
                plural(scan.matches, "matching line", "matching lines"),
                plural(scan.files_matched, "file", "files")
            ));
        }
    }
    if !scan.too_big.is_empty() {
        let named: Vec<String> = scan
            .too_big
            .iter()
            .take(NAMED_SKIPS)
            .map(|p| format!("`{p}`"))
            .collect();
        let more = scan.too_big.len().saturating_sub(NAMED_SKIPS);
        let more = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        notes.push(format!(
            "[not searched, over {} MiB: {}{more}; pass one as path to search it]",
            MAX_WALKED_FILE_BYTES >> 20,
            named.join(", ")
        ));
    }
    if walk_capped {
        notes.push(format!(
            "[searched only the first {} files; narrow with path or glob]",
            files.len()
        ));
    }
    let mut out = scan.out;
    out.extend(notes);
    Ok(out.join("\n"))
}
