//! Teams-safe Markdown formatting and chunking.
//!
//! Respects both character limits and Teams' ~28 KB activity payload ceiling, closes and reopens
//! fenced code blocks (` ``` ` and `~~~`) cleanly across chunk boundaries, and avoids splitting
//! inside Markdown links (`[label](url)`) or bare URLs.

use ouro_chat_sense::format::mobile_format;

/// Default UTF-8 byte cap for a single Teams message's text so the full Bot Framework JSON
/// activity envelope + escaping stays safely below Teams' ~28 KB limit.
pub const DEFAULT_TEAMS_MAX_BYTES: usize = 24_000;

/// Formats Markdown for Teams (flattening tables for mobile) and splits into chunks obeying both
/// `max_chars` and `max_bytes`.
pub fn chunk_teams_markdown(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    let formatted = mobile_format(text);
    chunk_markdown_bounded(&formatted, max_chars, max_bytes)
}

/// Splits Markdown into pieces of at most `max_chars` characters and `max_bytes` UTF-8 bytes
/// without leaving unclosed code fences or cutting mid-link when avoidable.
pub fn chunk_markdown_bounded(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    let max_chars = max_chars.max(16);
    let max_bytes = max_bytes.max(32);
    if fits(text, max_chars, max_bytes) {
        return vec![text.to_string()];
    }

    let mut out = Vec::new();
    let mut open_fence: Option<OpenFence> = None;
    let mut rest = text;

    while !rest.is_empty() {
        let prefix = open_fence
            .as_ref()
            .map(|f| format!("{}\n", f.header))
            .unwrap_or_default();
        if prefix.chars().count() + rest.chars().count() <= max_chars
            && prefix.len() + rest.len() <= max_bytes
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
        let (cut, skip) = best_cut(rest, hard, open_fence.is_some());

        let mut piece = format!("{prefix}{}", &rest[..cut]);
        open_fence = active_fence(&piece);
        if let Some(fence) = &open_fence {
            piece.push('\n');
            piece.push_str(&fence.marker);
        }
        out.push(piece);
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

/// Largest valid UTF-8 byte index `<= s.len()` with both char count `<= char_budget` and byte
/// length `<= byte_budget` (at least one full character when `s` is non-empty).
fn hard_limit(s: &str, char_budget: usize, byte_budget: usize) -> usize {
    let mut last_end = 0;
    for (count, (idx, ch)) in s.char_indices().enumerate() {
        let end = idx + ch.len_utf8();
        if count >= char_budget || end > byte_budget {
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
    let mut open: Option<OpenFence> = None;
    for line in piece.lines() {
        let trimmed = line.trim_start();
        if let Some(cur) = &open {
            let count = trimmed.chars().take_while(|&c| c == cur.fence_char).count();
            if count >= cur.fence_len && trimmed[count..].trim().is_empty() {
                open = None;
            }
        } else if let Some((ch, len, header)) = parse_fence_line(line) {
            open = Some(OpenFence {
                header,
                marker: std::iter::repeat_n(ch, len).collect(),
                fence_char: ch,
                fence_len: len,
            });
        }
    }
    open
}

/// Finds non-splittable Markdown link `[label](url)` and bare URL spans intersecting `..=hard`.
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
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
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

fn best_cut(s: &str, hard: usize, in_fence: bool) -> (usize, usize) {
    if hard >= s.len() {
        return (s.len(), 0);
    }
    let spans = if in_fence {
        Vec::new()
    } else {
        protected_spans(s, hard)
    };

    // If `hard` lands inside a protected link/URL span that starts > 0, cap the search window at
    // the start of that span so we cut cleanly before the link rather than breaking it.
    let mut effective_hard = hard;
    for &(start, end) in &spans {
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
        if s[..effective_hard].ends_with(' ') && effective_hard > 1 {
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
            if !inside_span(pos, &spans) {
                return (pos, sep.len());
            }
            search_end = pos;
        }
    }

    // Even if `pos <= min_cut`, prefer cutting before a link over breaking the link in half.
    if effective_hard < hard {
        return (effective_hard, 0);
    }

    (hard, 0)
}

fn inside_span(pos: usize, spans: &[(usize, usize)]) -> bool {
    spans.iter().any(|&(start, end)| pos > start && pos < end)
}
