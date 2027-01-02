//! Why an exact-text change missed, for `edit_file` and `apply_patch`: the closest text in the
//! file with its line numbers, the first line that differs and the likely cause (whitespace,
//! escaped line breaks, a change that is already in place), so the next call can be right
//! instead of a guess.

use ouro_core::outside::mark;
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Lines of the file shown on each side of the first difference.
const SNIPPET_RADIUS: usize = 2;
/// Characters of one line quoted in a diagnosis.
const QUOTE_CHARS: usize = 160;
/// Candidate placements scored in full.
const MAX_CANDIDATES: usize = 512;
/// Needle lines used to find candidate placements.
const MAX_ANCHORS: usize = 6;
/// Line numbers listed before the rest are only counted.
const LISTED_LINES: usize = 8;

/// How one line of the searched-for text must sit in a file line to be the same text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
    /// The whole line.
    Whole,
    /// The end of the line: the first line of a text that starts mid-line.
    End,
    /// The start of the line: the last line of a text that ends mid-line.
    Start,
    /// Anywhere in the line: a one-line text.
    Within,
}

fn holds(file: &str, needle: &str, fit: Fit) -> bool {
    match fit {
        Fit::Whole => file == needle,
        Fit::End => file.ends_with(needle),
        Fit::Start => file.starts_with(needle),
        Fit::Within => file.contains(needle),
    }
}

/// How a file line compares with the line it was expected to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Agreement {
    Missing,
    Differs,
    Similar,
    Spacing,
    Same,
}

/// `s` without any whitespace.
fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn bigrams(s: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<(char, char)> = chars.windows(2).map(|w| (w[0], w[1])).collect();
    out.sort_unstable();
    out
}

fn shared(a: &[(char, char)], b: &[(char, char)]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

/// 0 to 1: how alike two squashed lines are. Whole lines are compared both ways; a partial fit
/// asks how much of the needle appears in the line.
fn likeness(file: &str, needle: &str, fit: Fit) -> f64 {
    let (a, b) = (bigrams(file), bigrams(needle));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let common = shared(&a, &b) as f64;
    match fit {
        Fit::Whole => 2.0 * common / (a.len() + b.len()) as f64,
        _ => common / b.len() as f64,
    }
}

/// A line of the searched-for text with its squashed form and how it must fit.
struct NeedleLine<'a> {
    text: &'a str,
    squashed: String,
    fit: Fit,
}

fn compare(file: &str, file_squashed: &str, needle: &NeedleLine) -> (Agreement, f64) {
    if holds(file, needle.text, needle.fit) {
        (Agreement::Same, 1.0)
    } else if holds(file_squashed, &needle.squashed, needle.fit) {
        (Agreement::Spacing, 0.85)
    } else {
        let like = likeness(file_squashed, &needle.squashed, needle.fit);
        if like >= 0.5 {
            (Agreement::Similar, 0.7 * like)
        } else {
            (Agreement::Differs, 0.0)
        }
    }
}

/// The best placement of the searched-for text: file index of its first line (before the
/// file's start when negative) and how each of its lines compares.
struct Nearest {
    start: isize,
    agreements: Vec<Agreement>,
    score: f64,
}

impl Nearest {
    fn file_index(&self, i: usize) -> isize {
        self.start + i as isize
    }

    /// 1-based first and last file lines the placement covers, clamped to the file.
    fn span(&self, file_len: usize) -> (usize, usize) {
        let first = self.start.max(0) as usize + 1;
        let last = (self
            .file_index(self.agreements.len().saturating_sub(1))
            .max(0) as usize
            + 1)
        .min(file_len)
        .max(first.min(file_len));
        (first.min(file_len), last)
    }

    fn exact(&self) -> usize {
        self.agreements
            .iter()
            .filter(|a| **a == Agreement::Same)
            .count()
    }

    fn first_difference(&self) -> Option<usize> {
        self.agreements.iter().position(|a| *a != Agreement::Same)
    }
}

fn locate(file: &[&str], needle: &[NeedleLine], hint: Option<usize>) -> Option<Nearest> {
    if file.is_empty() || needle.is_empty() {
        return None;
    }
    let file_squashed: Vec<String> = file.iter().map(|l| squash(l)).collect();

    // Anchor on the most distinctive lines: the longest once whitespace is gone.
    let mut order: Vec<usize> = (0..needle.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(needle[i].squashed.chars().count()));
    let mut anchors: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| needle[i].squashed.chars().count() >= 3)
        .take(MAX_ANCHORS)
        .collect();
    if anchors.is_empty() {
        anchors = order
            .into_iter()
            .filter(|&i| !needle[i].squashed.is_empty())
            .take(MAX_ANCHORS)
            .collect();
    }

    let mut support: BTreeMap<isize, usize> = BTreeMap::new();
    for &i in &anchors {
        for (j, line) in file_squashed.iter().enumerate() {
            if holds(line, &needle[i].squashed, needle[i].fit) {
                *support.entry(j as isize - i as isize).or_default() += 1;
            }
        }
    }
    if support.is_empty() {
        // No line survives even with whitespace ignored: fall back to the most alike lines.
        for &i in anchors.iter().take(2) {
            let want = needle[i].squashed.chars().count();
            let mut alike: Vec<(f64, usize)> = file_squashed
                .iter()
                .enumerate()
                .filter(|(_, line)| {
                    let have = line.chars().count();
                    match needle[i].fit {
                        Fit::Whole => have * 2 >= want && have <= want * 2,
                        _ => have * 2 >= want,
                    }
                })
                .map(|(j, line)| (likeness(line, &needle[i].squashed, needle[i].fit), j))
                .filter(|(like, _)| *like >= 0.5)
                .collect();
            alike.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, j) in alike.into_iter().take(3) {
                *support.entry(j as isize - i as isize).or_default() += 1;
            }
        }
    }

    let mut starts: Vec<(isize, usize)> = support.into_iter().collect();
    starts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    starts.truncate(MAX_CANDIDATES);

    let mut best: Option<Nearest> = None;
    for (start, _) in starts {
        let mut agreements = Vec::with_capacity(needle.len());
        let mut score = 0.0;
        for (i, want) in needle.iter().enumerate() {
            let at = start + i as isize;
            if at < 0 || at as usize >= file.len() {
                agreements.push(Agreement::Missing);
                continue;
            }
            let (agreement, points) = compare(file[at as usize], &file_squashed[at as usize], want);
            agreements.push(agreement);
            score += points;
        }
        let candidate = Nearest {
            start,
            agreements,
            score,
        };
        let better = match &best {
            None => true,
            Some(current) => match candidate.score.total_cmp(&current.score) {
                Ordering::Greater => true,
                Ordering::Less => false,
                Ordering::Equal => hint.is_some_and(|h| {
                    candidate.start.abs_diff(h as isize) < current.start.abs_diff(h as isize)
                }),
            },
        };
        if better {
            best = Some(candidate);
        }
    }
    // Too little in common to be worth pointing at.
    best.filter(|b| b.score >= 0.35 * needle.len() as f64)
}

/// `"12"`, `"12 and 48"`, `"12, 48 and 97"`, or the first few and how many more.
pub(crate) fn line_list(lines: &[usize]) -> String {
    let shown: Vec<String> = lines
        .iter()
        .take(LISTED_LINES)
        .map(ToString::to_string)
        .collect();
    let more = lines.len().saturating_sub(LISTED_LINES);
    match shown.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) if more == 0 => format!("{} and {last}", rest.join(", ")),
        Some(_) => format!("{} and {more} more", shown.join(", ")),
    }
}

/// `"line 4"` or `"lines 4-9"`.
pub(crate) fn lines_span(first: usize, last: usize) -> String {
    if first == last {
        format!("line {first}")
    } else {
        format!("lines {first}-{last}")
    }
}

/// 1-based line holding byte `offset` of `text`.
pub(crate) fn line_at(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// 0-based starts of every place `block` occurs as whole lines in `file`.
pub(crate) fn block_positions<S: AsRef<str>>(file: &[S], block: &[&str]) -> Vec<usize> {
    if block.is_empty() || block.len() > file.len() {
        return Vec::new();
    }
    (0..=file.len() - block.len())
        .filter(|&s| {
            block
                .iter()
                .enumerate()
                .all(|(i, b)| file[s + i].as_ref() == *b)
        })
        .collect()
}

fn quote(line: &str) -> String {
    match line.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// File lines around 0-based `center`, numbered as `read_file` shows them.
fn snippet(file: &[&str], center: usize) -> String {
    mark("the file", &numbered(file, center))
}

fn numbered(file: &[&str], center: usize) -> String {
    let from = center.saturating_sub(SNIPPET_RADIUS);
    let to = (center + SNIPPET_RADIUS + 1).min(file.len());
    (from..to)
        .map(|i| format!("{:>6}\t{}", i + 1, quote(file[i])))
        .collect::<Vec<_>>()
        .join("\n")
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// `"1 tab"`, `"4 spaces"`, `"1 tab and 2 spaces"`, or `none` for no whitespace.
fn name_whitespace(ws: &str, none: &str) -> String {
    let tabs = ws.chars().filter(|&c| c == '\t').count();
    let spaces = ws.chars().filter(|&c| c == ' ').count();
    let other = ws.chars().count() - tabs - spaces;
    let mut parts = Vec::new();
    if tabs > 0 {
        parts.push(plural(tabs, "tab"));
    }
    if spaces > 0 {
        parts.push(plural(spaces, "space"));
    }
    if other > 0 {
        parts.push(plural(other, "other whitespace character"));
    }
    if parts.is_empty() {
        none.to_string()
    } else {
        parts.join(" and ")
    }
}

/// What differs between two lines that are equal once whitespace is ignored.
fn spacing_difference(file: &str, needle: &str, line: usize, whose: &str) -> String {
    if squash(file) == squash(needle) {
        let indent = |s: &str| s.len() - s.trim_start().len();
        let (fi, ni) = (&file[..indent(file)], &needle[..indent(needle)]);
        if fi != ni {
            return format!(
                "line {line} starts with {} in the file but {} in {whose}",
                name_whitespace(fi, "no indentation"),
                name_whitespace(ni, "no indentation")
            );
        }
        let (ft, nt) = (
            &file[file.trim_end().len()..],
            &needle[needle.trim_end().len()..],
        );
        if ft != nt {
            return format!(
                "line {line} ends with {} in the file but {} in {whose}",
                name_whitespace(ft, "no trailing whitespace"),
                name_whitespace(nt, "no trailing whitespace")
            );
        }
    }
    format!("line {line} is spaced differently in the file than in {whose}")
}

/// `s` with its first letter in upper case, to start a sentence.
fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Explains a placement that is not exact: whitespace only, or the first real difference.
/// `whose` names the searched-for text in a sentence and `label` beside its quoted line.
fn describe(
    file: &[&str],
    needle: &[NeedleLine],
    near: &Nearest,
    whose: &str,
    label: &str,
) -> String {
    let (first, last) = near.span(file.len());
    let span = lines_span(first, last);
    let Some(d) = near.first_difference() else {
        return format!(
            "Every line of {whose} matches {span}, but not with the same line endings: the file mixes CRLF and LF."
        );
    };
    let at = near.file_index(d);
    if near.agreements[d] == Agreement::Missing {
        let edge = if at < 0 {
            "starts before line 1".to_string()
        } else {
            format!("runs past the last line ({})", file.len())
        };
        let center = at.clamp(0, file.len() as isize - 1) as usize;
        return format!(
            "The closest text is {span}, where {} of {} lines match exactly, but {whose} {edge}:\n{}",
            near.exact(),
            needle.len(),
            snippet(file, center)
        );
    }
    let at = at as usize;
    let all_spacing = near.agreements.iter().all(|a| *a >= Agreement::Spacing);
    if all_spacing {
        return format!(
            "{} matches {span} except for whitespace: {}. Copy the exact whitespace from the file:\n{}",
            capitalized(whose),
            spacing_difference(file[at], needle[d].text, at + 1, whose),
            snippet(file, at)
        );
    }
    let lead = if needle.len() == 1 {
        format!("The closest text is line {}:", at + 1)
    } else {
        format!(
            "The closest text is {span}, where {} of {} lines match exactly. The first difference is line {}:",
            near.exact(),
            needle.len(),
            at + 1
        )
    };
    format!(
        "{lead}\n  {:<6}`{}`\n{}",
        format!("{label}:"),
        quote(needle[d].text),
        mark(
            "the file",
            &format!(
                "  {:<6}`{}`\n{}",
                "file:",
                quote(file[at]),
                numbered(file, at)
            )
        )
    )
}

fn read_hint(file_len: usize, first: usize, last: usize) -> String {
    format!(
        "read_file with start_line {} and end_line {} shows the current text.",
        first.saturating_sub(SNIPPET_RADIUS).max(1),
        (last + SNIPPET_RADIUS).min(file_len)
    )
}

/// `old`'s lines with how each must sit in a file line: a text may start and end mid-line.
fn needle_lines(old: &str) -> Vec<NeedleLine<'_>> {
    let mut parts: Vec<&str> = old
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let ends_at_line_end = old.ends_with('\n');
    if ends_at_line_end && parts.len() > 1 {
        parts.pop();
    }
    let n = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let fit = match (i == 0, i + 1 == n) {
                (true, true) if ends_at_line_end => Fit::End,
                (true, true) => Fit::Within,
                (true, false) => Fit::End,
                (false, true) if ends_at_line_end => Fit::Whole,
                (false, true) => Fit::Start,
                (false, false) => Fit::Whole,
            };
            NeedleLine {
                text,
                squashed: squash(text),
                fit,
            }
        })
        .collect()
}

/// Why `old` is not in `text`, for `edit_file`. `display` names the file.
pub(crate) fn edit_miss(display: &str, text: &str, old: &str, new: &str) -> String {
    let mut out = format!("`old` was not found in {display}; nothing changed.");
    let file: Vec<&str> = text.lines().collect();
    if file.is_empty() {
        out.push_str(" The file is empty; use write_file to give it content.");
        return out;
    }

    // A retried edit: the replacement text is already there.
    if squash(new).chars().count() >= 3
        && !old.contains(new)
        && let Some(at) = text.find(new)
    {
        let line = line_at(text, at);
        let span = new.trim_end_matches('\n').matches('\n').count();
        out.push_str(&format!(
            " `new` already appears at line {line}, so this edit may already be in place:\n{}\n{}",
            snippet(&file, line - 1),
            read_hint(file.len(), line, line + span)
        ));
        return out;
    }

    // Line breaks, tabs or quotes sent as backslash sequences.
    if old.contains('\\') {
        let unescaped = old
            .replace("\\r\\n", "\n")
            .replace("\\n", "\n")
            .replace("\\t", "\t")
            .replace("\\\"", "\"");
        if unescaped != old
            && let Some(at) = text.find(&unescaped)
        {
            out.push_str(&format!(
                " `old` holds backslash sequences such as `\\n`, `\\t` or `\\\"` where the file has real line breaks, tabs or quotes; written out, it matches at line {}. Send `old` and `new` with the real characters.",
                line_at(text, at)
            ));
            return out;
        }
    }

    let needle = needle_lines(old);
    match locate(&file, &needle, None) {
        Some(near) => {
            let (first, last) = near.span(file.len());
            out.push(' ');
            out.push_str(&describe(&file, &needle, &near, "`old`", "old"));
            out.push('\n');
            out.push_str(&read_hint(file.len(), first, last));
        }
        None => out.push_str(&format!(
            " Nothing in {display} resembles it: check the path, or search for a distinctive word with grep."
        )),
    }
    out
}

/// Why a hunk's old lines (context and removals) are not in the file, for `apply_patch`.
/// `expected` is the 0-based line its `@@` header names, when it names one.
pub(crate) fn hunk_miss(
    file: &[&str],
    old_lines: &[&str],
    new_lines: &[&str],
    expected: Option<usize>,
    anchor: Option<&str>,
) -> String {
    if file.is_empty() {
        return "The file is empty.".into();
    }
    if !new_lines.is_empty()
        && new_lines != old_lines
        && let Some(&at) = block_positions(file, new_lines).first()
    {
        return format!(
            "The hunk's result is already at {}, so the patch may already be applied:\n{}",
            lines_span(at + 1, at + new_lines.len()),
            snippet(file, at)
        );
    }
    let mut out = String::new();
    if let Some(anchor) = anchor.filter(|a| !a.trim().is_empty())
        && !file.iter().any(|l| l.contains(anchor.trim()))
    {
        out.push_str(&format!(
            "The hunk's `@@` line names `{}`, which is not in the file. ",
            anchor.trim()
        ));
    }
    let needle: Vec<NeedleLine> = old_lines
        .iter()
        .map(|text| NeedleLine {
            text,
            squashed: squash(text),
            fit: Fit::Whole,
        })
        .collect();
    match locate(file, &needle, expected) {
        Some(near) => {
            let (first, last) = near.span(file.len());
            out.push_str(&describe(file, &needle, &near, "the hunk", "hunk"));
            if let Some(e) = expected
                && e as isize != near.start
            {
                out.push_str(&format!(
                    "\nThe hunk's header says line {}.",
                    e + 1
                ));
            }
            out.push('\n');
            out.push_str(&read_hint(file.len(), first, last));
        }
        None => out.push_str(
            "Nothing in the file resembles the hunk's context and removed lines: re-read the file and rebuild the hunk.",
        ),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_lists_read_naturally() {
        assert_eq!(line_list(&[]), "");
        assert_eq!(line_list(&[4]), "4");
        assert_eq!(line_list(&[4, 9]), "4 and 9");
        assert_eq!(line_list(&[1, 2, 3]), "1, 2 and 3");
        assert_eq!(
            line_list(&(1..=10).collect::<Vec<_>>()),
            "1, 2, 3, 4, 5, 6, 7, 8 and 2 more"
        );
    }

    #[test]
    fn whitespace_is_named_precisely() {
        assert_eq!(
            spacing_difference("\tfoo();", "    foo();", 3, "`old`"),
            "line 3 starts with 1 tab in the file but 4 spaces in `old`"
        );
        assert_eq!(
            spacing_difference("foo();  ", "foo();", 9, "the hunk"),
            "line 9 ends with 2 spaces in the file but no trailing whitespace in the hunk"
        );
        assert_eq!(
            spacing_difference("a(b, c)", "a(b,c)", 1, "`old`"),
            "line 1 is spaced differently in the file than in `old`"
        );
    }

    #[test]
    fn needle_fits_follow_where_old_starts_and_ends() {
        let fits = |old: &str| needle_lines(old).iter().map(|n| n.fit).collect::<Vec<_>>();
        assert_eq!(fits("mid"), vec![Fit::Within]);
        assert_eq!(fits("whole line\n"), vec![Fit::End]);
        assert_eq!(fits("a\nb\nc"), vec![Fit::End, Fit::Whole, Fit::Start]);
        assert_eq!(fits("a\nb\n"), vec![Fit::End, Fit::Whole]);
    }

    #[test]
    fn the_closest_placement_wins_and_prefers_the_hinted_line() {
        let file = ["fn a() {", "    one();", "}", "fn b() {", "    one();", "}"];
        let needle: Vec<NeedleLine> = ["    one();", "}"]
            .iter()
            .map(|t| NeedleLine {
                text: t,
                squashed: squash(t),
                fit: Fit::Whole,
            })
            .collect();
        let near = locate(&file, &needle, Some(4)).unwrap();
        assert_eq!(near.start, 4);
        let near = locate(&file, &needle, Some(0)).unwrap();
        assert_eq!(near.start, 1);
        assert!(locate(&file, &[], None).is_none());
    }

    #[test]
    fn unrelated_text_is_not_pointed_at() {
        let file = ["alpha", "beta", "gamma"];
        let needle = needle_lines("completely different words here");
        assert!(locate(&file, &needle, None).is_none());
    }
}
