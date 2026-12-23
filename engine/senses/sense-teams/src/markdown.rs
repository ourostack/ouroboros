//! Teams-safe Markdown formatting and chunking.
//!
//! Respects both character limits and Teams' ~28 KB activity payload ceiling, closes and reopens
//! fenced code blocks (` ``` ` and `~~~`) cleanly across chunk boundaries, and avoids splitting
//! inside Markdown links (`[label](url)`) or bare URLs.

use crate::emoji;
use ouro_chat_sense::format::mobile_format;
use unicode_segmentation::UnicodeSegmentation;

/// Default UTF-8 byte cap for a single Teams message's text so the full Bot Framework JSON
/// activity envelope + escaping stays safely below Teams' ~28 KB limit.
pub const DEFAULT_TEAMS_MAX_BYTES: usize = 24_000;

/// Formats Markdown for Teams (flattening tables for mobile, keeping every line break) and splits
/// into chunks obeying both `max_chars` and `max_bytes`.
pub fn chunk_teams_markdown(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    let wire = emoji::render(text, max_chars, max_bytes);
    let formatted = keep_line_breaks(&mobile_format(&wire));
    chunk_markdown_bounded(&formatted, max_chars, max_bytes)
}

/// Turns each line break inside a paragraph into a paragraph break. Teams renders a lone newline
/// there as nothing at all, so `- last item\nNext` would read `last itemNext`. Lines that start
/// their own block, and code, stay as they are.
fn keep_line_breaks(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut fence: Option<OpenFence> = None;
    // The line above, while it is one that this line could be joined to.
    let mut above: Option<&str> = None;
    let (mut in_list, mut in_code) = (false, false);
    for mut line in text.lines() {
        let body = unquoted(line);
        let was_fenced = fence.is_some();
        track_fence(&mut fence, body);
        if was_fenced || fence.is_some() || body.is_empty() {
            above = None;
            in_code = false;
            out.push(line);
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        in_list = item_number(body).is_some() || (in_list && indented);
        in_code = !in_list
            && (line.starts_with("    ") || line.starts_with('\t'))
            && (in_code || above.is_none());
        if let Some(prev) = above
            && !in_code
            && !starts_item_after(body, unquoted(prev))
        {
            let both_quoted = is_quoted(prev) && is_quoted(line);
            if both_quoted || !is_quoted(line) {
                out.push(if both_quoted { ">" } else { "" });
            }
            if !in_list {
                // After a blank line, a deep indent would turn the text into code.
                line = line.trim_start();
            }
        }
        above = Some(line);
        out.push(line);
    }
    out.join("\n")
}

fn is_quoted(line: &str) -> bool {
    line.trim_start().starts_with('>')
}

fn unquoted(line: &str) -> &str {
    line.trim_start_matches(['>', ' ', '\t'])
}

/// The number a list item starts with (a bullet counts as 1), or `None` for any other line.
fn item_number(body: &str) -> Option<&str> {
    let digits = body.bytes().take_while(u8::is_ascii_digit).count();
    let (number, marks) = match digits {
        0 => ("1", ['-', '*', '+'].as_slice()),
        _ => (&body[..digits], ['.', ')'].as_slice()),
    };
    let rest = body[digits..].strip_prefix(marks)?;
    (rest.is_empty() || rest.starts_with([' ', '\t'])).then_some(number)
}

/// Whether `body` starts a list item right under `prev`: Markdown lets only an item numbered 1
/// interrupt a paragraph.
fn starts_item_after(body: &str, prev: &str) -> bool {
    item_number(body).is_some_and(|n| n == "1" || item_number(prev).is_some())
}

/// Splits Markdown into pieces of at most `max_chars` characters and `max_bytes` UTF-8 bytes
/// without leaving unclosed code fences or cutting mid-link when avoidable.
pub fn chunk_markdown_bounded(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    let max_chars = max_chars.max(16);
    let max_bytes = max_bytes.max(32);
    if fits(text, max_chars, max_bytes) {
        return vec![text.to_string()];
    }

    let text = fit_existing_pictures(text, max_chars, max_bytes);
    let pictures: Vec<_> = emoji::pictures(&text).collect();
    let mut out = Vec::new();
    let mut open_fence: Option<OpenFence> = None;
    let mut rest = text.as_ref();

    while !rest.is_empty() {
        let prefix = open_fence
            .as_ref()
            .map(|f| format!("{}\n", f.header))
            .unwrap_or_default();
        if prefix.len() + rest.len() <= max_bytes
            && prefix.chars().count() + rest.chars().count() <= max_chars
        {
            out.push(format!("{prefix}{rest}"));
            break;
        }

        // Reserve room for reopening prefix plus a possible closing fence (`\n``` ` or `\n~~~`).
        let close_reserve = open_fence.as_ref().map_or(4, |f| f.marker.len() + 1).max(4);
        let char_budget = max_chars
            .saturating_sub(prefix.chars().count() + close_reserve)
            .max(8);
        let byte_budget = max_bytes
            .saturating_sub(prefix.len() + close_reserve)
            .max(8);

        let hard = hard_limit(rest, char_budget, byte_budget);
        let offset = text.len() - rest.len();
        let first = pictures.partition_point(|r| r.end <= offset);
        let mut spans = if open_fence.is_some() {
            Vec::new()
        } else {
            protected_spans(rest, hard)
        };
        // A chunk that reopens a fence can close it and continue with a native emoji.
        spans.extend(
            pictures[first..]
                .iter()
                .take_while(|r| r.start < offset + hard)
                .map(|r| (r.start.saturating_sub(offset), r.end - offset)),
        );
        let (cut, skip) = best_cut(
            rest,
            hard,
            &spans,
            max_chars.saturating_sub(prefix.chars().count()),
            max_bytes.saturating_sub(prefix.len()),
        );

        let mut piece = format!("{prefix}{}", &rest[..cut]);
        open_fence = active_fence(&piece);
        if let Some(fence) = &open_fence {
            piece.push('\n');
            piece.push_str(&fence.marker);
        }
        // Two exact-fit pictures may leave just their separator between chunks.
        if !piece.trim().is_empty() {
            out.push(piece);
        }
        rest = &rest[cut + skip..];
    }

    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn fits(s: &str, max_chars: usize, max_bytes: usize) -> bool {
    s.len() <= max_bytes && s.chars().count() <= max_chars
}

/// Even a hand-written picture that cannot fit on its own keeps its alternative text.
fn fit_existing_pictures(
    text: &str,
    max_chars: usize,
    max_bytes: usize,
) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut at = 0;
    for range in emoji::pictures(text) {
        let tag = &text[range.clone()];
        if !fits(tag, max_chars, max_bytes)
            && let Some(alt) = crate::smiley::attr(tag, "alt").filter(|s| !s.is_empty())
        {
            out.push_str(&text[at..range.start]);
            out.push_str(&alt);
            at = range.end;
        }
    }
    if at == 0 {
        return text.into();
    }
    out.push_str(&text[at..]);
    out.into()
}

/// Largest valid UTF-8 byte index `<= s.len()` with both char count `<= char_budget` and byte
/// length `<= byte_budget` (at least one full character when `s` is non-empty).
fn hard_limit(s: &str, char_budget: usize, byte_budget: usize) -> usize {
    let mut last_end = 0;
    let mut count = 0;
    for (idx, grapheme) in s.grapheme_indices(true) {
        let end = idx + grapheme.len();
        count += grapheme.chars().count();
        if count > char_budget || end > byte_budget {
            return if last_end > 0 { last_end } else { end };
        }
        last_end = end;
    }
    s.len()
}

#[derive(Debug, Clone)]
struct OpenFence {
    header: String,
    marker: String,
    fence_char: char,
    fence_len: usize,
}

fn parse_fence_line(line: &str) -> Option<(char, usize, String)> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    let rest = &trimmed[len..];
    // Backtick info strings cannot contain backticks (CommonMark rule).
    if ch == '`' && rest.contains('`') {
        return None;
    }
    Some((ch, len, trimmed.trim_end().to_string()))
}

fn active_fence(piece: &str) -> Option<OpenFence> {
    let mut open = None;
    for line in piece.lines() {
        track_fence(&mut open, line);
    }
    open
}

/// Opens or closes `open` as `line` does.
fn track_fence(open: &mut Option<OpenFence>, line: &str) {
    let trimmed = line.trim_start();
    if let Some(cur) = open {
        let count = trimmed.chars().take_while(|&c| c == cur.fence_char).count();
        if count >= cur.fence_len && trimmed[count..].trim().is_empty() {
            *open = None;
        }
    } else if let Some((ch, len, header)) = parse_fence_line(line) {
        *open = Some(OpenFence {
            header,
            marker: std::iter::repeat_n(ch, len).collect(),
            fence_char: ch,
            fence_len: len,
        });
    }
}

/// Finds non-splittable Markdown links and bare URLs intersecting `..=hard`.
fn protected_spans(s: &str, scan_limit: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < scan_limit {
        if bytes[i] == b'['
            && let Some(end) = parse_markdown_link(s, i)
        {
            spans.push((i, end));
            i = end;
            continue;
        }
        if (s[i..].starts_with("https://") || s[i..].starts_with("http://"))
            && (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'(')
        {
            let mut end = i;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'<' {
                end += 1;
            }
            if end > i + 8 {
                spans.push((i, end));
                i = end;
                continue;
            }
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    spans
}

fn parse_markdown_link(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'\n' => return None,
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                i += 1;
                if bracket_depth == 0 {
                    break;
                }
            }
            _ => i += 1,
        }
    }
    if bracket_depth != 0 || bytes.get(i) != Some(&b'(') {
        return None;
    }
    i += 1;
    let mut paren_depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'\n' => return None,
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth -= 1;
                i += 1;
                if paren_depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn best_cut(
    s: &str,
    hard: usize,
    spans: &[(usize, usize)],
    max_chars: usize,
    max_bytes: usize,
) -> (usize, usize) {
    if hard >= s.len() {
        return (s.len(), 0);
    }
    // If `hard` lands inside a protected link/URL span that starts > 0, cap the search window at
    // the start of that span so we cut cleanly before the link rather than breaking it.
    let mut effective_hard = hard;
    for &(start, end) in spans {
        // A single span can fit exactly if we don't reserve a closing fence it doesn't need.
        if start == 0 && hard < end && fits(&s[..end], max_chars, max_bytes) {
            return (end, 0);
        }
        if start < hard && hard < end && start > 0 {
            effective_hard = start;
            break;
        }
    }

    // If backing up to `start` gave us a boundary right after whitespace/newline, consume that
    // separator cleanly so the next chunk starts cleanly at the link.
    if effective_hard < hard {
        if s[..effective_hard].ends_with("\n\n") && effective_hard > 2 {
            return (effective_hard - 2, 2);
        }
        if s[..effective_hard].ends_with('\n') && effective_hard > 1 {
            return (effective_hard - 1, 1);
        }
    }

    let window = &s[..effective_hard];
    let min_cut = effective_hard / 4;
    for sep in ["\n\n", "\n", " "] {
        let mut search_end = window.len();
        while let Some(pos) = window[..search_end].rfind(sep) {
            if pos <= min_cut {
                break;
            }
            if !inside_span(pos, spans) {
                return (pos, sep.len());
            }
            search_end = pos;
        }
    }

    // Even if `pos <= min_cut`, prefer cutting before a link over breaking the link in half.
    if effective_hard < hard {
        if window.ends_with(' ') && effective_hard > 1 {
            return (effective_hard - 1, 1);
        }
        return (effective_hard, 0);
    }

    (hard, 0)
}

fn inside_span(pos: usize, spans: &[(usize, usize)]) -> bool {
    spans.iter().any(|&(start, end)| pos > start && pos < end)
}
