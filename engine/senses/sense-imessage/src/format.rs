//! Clean plain-text formatting and URL-safe chunking for Apple iMessage.
//!
//! iMessage renders plain text rather than Markdown, so headings, tables, links, inline emphasis,
//! and fenced code markers are converted into clean, phone-readable text with auto-linkable URLs
//! that are never split across chunk boundaries.

/// Converts Markdown text into clean, phone-friendly plain text for iMessage.
pub fn format_for_imessage(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;
    let mut header: Option<Vec<String>> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((fence_ch, fence_len)) = open_fence {
            let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
            if count >= fence_len && trimmed[count..].trim().is_empty() {
                open_fence = None;
                continue;
            }
            // Keep code block body intact without stripping Markdown tokens inside code.
            out.push(line.trim_end().to_string());
            continue;
        }
        if let Some((fence_ch, fence_len)) = parse_fence_open(trimmed) {
            open_fence = Some((fence_ch, fence_len));
            header = None;
            continue;
        }
        if is_table_row(trimmed) {
            let cells = table_cells(trimmed);
            if cells.iter().all(|c| is_table_divider(c)) {
                continue;
            }
            match &header {
                None => header = Some(cells),
                Some(h) => {
                    let row = h
                        .iter()
                        .zip(&cells)
                        .map(|(k, v)| {
                            format!(
                                "{}: {}",
                                format_inline_markdown(k),
                                format_inline_markdown(v)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push(format!("- {row}"));
                }
            }
            continue;
        }
        header = None;
        if is_horizontal_rule(trimmed) {
            out.push(String::new());
            continue;
        }
        if let Some(h) = strip_atx_heading(trimmed) {
            out.push(format_inline_markdown(h));
            continue;
        }
        out.push(format_inline_markdown(line.trim_end()));
    }

    let mut collapsed: Vec<String> = Vec::new();
    for line in out {
        if line.is_empty() && collapsed.last().is_some_and(String::is_empty) {
            continue;
        }
        collapsed.push(line);
    }
    collapsed.join("\n").trim().to_string()
}

/// Splits plain text into chunks of at most `limit` characters, preferring paragraph, line, and
/// word boundaries while avoiding splits inside bare URLs or UTF-8 codepoints.
pub fn chunk_imessage(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(16);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.chars().count() <= limit {
            out.push(rest.to_string());
            break;
        }
        let hard = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(i, _)| i);
        let (cut, skip) = best_cut(rest, hard);
        out.push(rest[..cut].to_string());
        rest = &rest[cut + skip..];
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn best_cut(s: &str, hard: usize) -> (usize, usize) {
    if hard >= s.len() {
        return (s.len(), 0);
    }
    let urls = url_spans(s, hard);
    let mut effective_hard = hard;
    for &(start, end) in &urls {
        if start < hard && hard < end && start > 0 {
            effective_hard = start;
            break;
        }
    }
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
            if !urls.iter().any(|&(start, end)| pos > start && pos < end) {
                return (pos, sep.len());
            }
            search_end = pos;
        }
    }
    if effective_hard < hard {
        return (effective_hard, 0);
    }
    (hard, 0)
}

fn url_spans(s: &str, scan_limit: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < scan_limit {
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

fn parse_fence_open(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    if ch == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn strip_atx_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
        Some(rest.trim().trim_end_matches('#').trim())
    } else {
        None
    }
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let mut chars = compact.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|c| c == first)
}

fn is_table_row(t: &str) -> bool {
    t.starts_with('|') && t.ends_with('|') && t.len() > 2
}

fn table_cells(t: &str) -> Vec<String> {
    t.trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn is_table_divider(c: &str) -> bool {
    !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
}

/// Strips inline Markdown syntax cleanly while preserving URLs, snake_case identifiers, math
/// expressions (`2 * 3 * 4`), list bullets (`* item`), and unclosed streaming prefixes.
fn format_inline_markdown(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        // Inline code span: `code`
        if bytes[i] == b'`' {
            let ticks = line[i..].bytes().take_while(|&b| b == b'`').count();
            let marker = &line[i..i + ticks];
            if let Some(rel_end) = line[i + ticks..].find(marker) {
                let inner = &line[i + ticks..i + ticks + rel_end];
                out.push_str(inner);
                i += ticks + rel_end + ticks;
                continue;
            }
        }

        // Preserve bare URLs verbatim so underscores or asterisks inside URLs are never touched.
        if (line[i..].starts_with("https://") || line[i..].starts_with("http://"))
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut end = i;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            out.push_str(&line[i..end]);
            i = end;
            continue;
        }

        // Markdown image: ![alt](url)
        if bytes[i] == b'!'
            && bytes.get(i + 1) == Some(&b'[')
            && let Some((label, url, next)) = parse_link(line, i + 1)
        {
            let clean_label = format_inline_markdown(label.trim());
            if clean_label.is_empty() || clean_label == url {
                out.push_str(url);
            } else {
                out.push_str(&clean_label);
                out.push_str(": ");
                out.push_str(url);
            }
            i = next;
            continue;
        }

        // Markdown link: [label](url)
        if bytes[i] == b'['
            && let Some((label, url, next)) = parse_link(line, i)
        {
            let clean_label = format_inline_markdown(label.trim());
            if clean_label.is_empty() || clean_label == url {
                out.push_str(url);
            } else {
                out.push_str(&clean_label);
                out.push_str(": ");
                out.push_str(url);
            }
            i = next;
            continue;
        }

        // Double-marker emphasis: **bold**, __bold__, ~~strike~~
        if i + 2 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'_' && bytes[i + 1] == b'_')
                || (bytes[i] == b'~' && bytes[i + 1] == b'~'))
        {
            let marker = &line[i..i + 2];
            let prev_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            let allow_open = bytes[i] != b'_' || !prev_alnum;
            if allow_open
                && !line[i + 2..].starts_with(char::is_whitespace)
                && let Some(rel_end) = find_closing_double(line, i + 2, marker)
            {
                let inner = &line[i + 2..i + 2 + rel_end];
                out.push_str(&format_inline_markdown(inner));
                i += 2 + rel_end + 2;
                continue;
            }
        }

        // Single-asterisk italic: *text* (never matches bullet `* item` or math `2 * 3 * 4`)
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && !line[i + 1..].starts_with(char::is_whitespace)
            && bytes.get(i + 1) != Some(&b'*')
            && let Some(rel_end) = find_closing_single_star(line, i + 1)
        {
            let inner = &line[i + 1..i + 1 + rel_end];
            out.push_str(&format_inline_markdown(inner));
            i += 1 + rel_end + 1;
            continue;
        }

        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn parse_link(s: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth != 0 || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &s[start + 1..i];
    let url_start = i + 2;
    let mut j = url_start;
    let mut pdepth = 1usize;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' if j + 1 < bytes.len() => j += 2,
            b'(' => {
                pdepth += 1;
                j += 1;
            }
            b')' => {
                pdepth -= 1;
                if pdepth == 0 {
                    let url = s[url_start..j].trim();
                    if url.is_empty() {
                        return None;
                    }
                    return Some((label, url, j + 1));
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    None
}

fn find_closing_double(s: &str, from: usize, marker: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let is_underscore = marker == "__";
    let mut offset = 0;
    while let Some(rel) = s[from + offset..].find(marker) {
        let idx = from + offset + rel;
        let inner = &s[from..idx];
        let next_alnum = bytes
            .get(idx + 2)
            .is_some_and(|b| b.is_ascii_alphanumeric());
        if !inner.is_empty()
            && !inner.ends_with(char::is_whitespace)
            && (!is_underscore || !next_alnum)
        {
            return Some(idx - from);
        }
        offset = idx - from + 1;
    }
    None
}

fn find_closing_single_star(s: &str, from: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut idx = from;
    while idx < bytes.len() {
        if bytes[idx] == b'*' {
            let inner = &s[from..idx];
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return Some(idx - from);
            }
        }
        idx += 1;
    }
    None
}
