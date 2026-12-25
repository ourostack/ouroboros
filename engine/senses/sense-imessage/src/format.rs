//! Clean text, rich-text ranges and URL-safe chunking for Apple iMessage.
//!
//! iMessage doesn't read Markdown, so a reply is rewritten to read well on a phone: emphasis,
//! heading and inline-code markers go; a link becomes `label (url)`, or just the URL when the
//! label only repeats it, so iMessage can make it tappable; list items keep their indentation
//! with `-` bullets; a table becomes one `- header: value` line per row; and fenced code keeps
//! every line and indent, set apart by a blank line on each side.
//!
//! What the markers meant is kept beside the text as [`StyleRange`]s: `**bold**` and headings
//! are bold, `*italic*` is italic, `~~struck~~` is struck through and `<u>underlined</u>` is
//! underlined. The text alone always reads right, so a chat that can't show formatting (SMS, or
//! a BlueBubbles server without it) gets the same words, plain.
//!
//! A reply too long for one message is split at the most natural place that fits: a paragraph
//! break, then a line break, then the end of a sentence, then a space. A split never lands inside
//! a URL or a character (emoji sequences included), and the last message is left long enough to
//! read on its own rather than a stray word.

use serde::Serialize;
use std::ops::Range;

/// A way iMessage can show a run of text, by the name BlueBubbles gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    Bold,
    Italic,
    Underline,
    Strikethrough,
}

/// One entry of BlueBubbles' `textFormatting`. `start` and `length` count UTF-16 code units, as
/// Apple's strings do, so an emoji before the range counts as two or more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StyleRange {
    pub start: usize,
    pub length: usize,
    pub styles: Vec<Style>,
}

/// One iMessage: its text and how to show parts of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Bubble {
    pub text: String,
    pub formatting: Vec<StyleRange>,
}

/// Converts Markdown into the messages to send, each at most `limit` characters (see
/// [`chunk_imessage`]). Formatting that runs across a split carries on in the next message.
pub fn render_imessage(markdown: &str, limit: usize) -> Vec<Bubble> {
    let rich = format_rich(markdown);
    chunk_ranges(&rich.text, limit)
        .into_iter()
        .map(|part| rich.slice(part).into_bubble())
        .collect()
}

/// Converts Markdown text into clean, phone-friendly plain text for iMessage.
pub fn format_for_imessage(text: &str) -> String {
    format_rich(text).text
}

/// Text with the styles its Markdown gave it, as byte ranges.
#[derive(Clone, Default)]
struct Rich {
    text: String,
    spans: Vec<(Range<usize>, Style)>,
}

impl Rich {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            spans: Vec::new(),
        }
    }

    fn push(&mut self, other: Rich) {
        let at = self.text.len();
        self.text.push_str(&other.text);
        self.spans.extend(
            other
                .spans
                .into_iter()
                .map(|(r, style)| (r.start + at..r.end + at, style)),
        );
    }

    /// The whole text in `style`, on top of the styles it has.
    fn styled(mut self, style: Style) -> Self {
        if !self.text.is_empty() {
            self.spans.retain(|(_, s)| *s != style);
            self.spans.insert(0, (0..self.text.len(), style));
        }
        self
    }

    fn slice(&self, part: Range<usize>) -> Self {
        Self {
            text: self.text[part.clone()].to_string(),
            spans: self
                .spans
                .iter()
                .filter_map(|(r, style)| {
                    let (start, end) = (r.start.max(part.start), r.end.min(part.end));
                    (start < end).then(|| (start - part.start..end - part.start, *style))
                })
                .collect(),
        }
    }

    fn trim_start(&self) -> Self {
        self.slice(self.text.len() - self.text.trim_start().len()..self.text.len())
    }

    fn trim_end(&self) -> Self {
        self.slice(0..self.text.trim_end().len())
    }

    fn trim(&self) -> Self {
        self.trim_end().trim_start()
    }

    fn join(parts: Vec<Rich>, separator: &str) -> Self {
        let mut out = Rich::default();
        for (i, part) in parts.into_iter().enumerate() {
            if i > 0 {
                out.text.push_str(separator);
            }
            out.push(part);
        }
        out
    }

    fn into_bubble(self) -> Bubble {
        let utf16 = |s: &str| s.encode_utf16().count();
        let formatting = self
            .spans
            .iter()
            .map(|(r, style)| StyleRange {
                start: utf16(&self.text[..r.start]),
                length: utf16(&self.text[r.clone()]),
                styles: vec![*style],
            })
            .collect();
        Bubble {
            text: self.text,
            formatting,
        }
    }
}

fn format_rich(text: &str) -> Rich {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<Line> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        let trimmed = line.trim_start();
        i += 1;
        if let Some(fence) = Fence::open(line) {
            let mut body: Vec<String> = Vec::new();
            while i < lines.len() {
                let code = lines[i].trim_end();
                i += 1;
                if fence.closes(code) {
                    break;
                }
                body.push(fence.dedent(code).to_string());
            }
            while body.last().is_some_and(|l| l.trim().is_empty()) {
                body.pop();
            }
            let first = body.iter().position(|l| !l.trim().is_empty());
            if let Some(first) = first {
                out.push(Line::Blank);
                out.extend(body.into_iter().skip(first).map(Line::Code));
                out.push(Line::Blank);
            }
            continue;
        }
        if trimmed.contains('|')
            && let Some(divider) = lines.get(i)
            && is_table_divider(divider.trim())
        {
            let header = table_cells(trimmed);
            i += 1;
            let mut rows = 0;
            while let Some(row) = lines.get(i).map(|l| l.trim())
                && row.contains('|')
                && Fence::open(row).is_none()
            {
                out.push(Line::Text(table_row(&header, &table_cells(row))));
                rows += 1;
                i += 1;
            }
            if rows == 0 {
                let names: Vec<Rich> = header
                    .iter()
                    .map(|c| format_inline(c).trim())
                    .filter(|c| !c.text.is_empty())
                    .collect();
                out.push(Line::Text(Rich::join(names, ", ")));
            }
            continue;
        }
        if trimmed.is_empty() || is_horizontal_rule(trimmed) {
            out.push(Line::Blank);
            continue;
        }
        if is_setext_underline(trimmed)
            && let Some(Line::Text(heading)) = out.last_mut()
        {
            *heading = std::mem::take(heading).styled(Style::Bold);
            continue;
        }
        if let Some(heading) = strip_atx_heading(trimmed) {
            out.push(Line::Blank);
            out.push(Line::Text(
                format_inline(heading).trim().styled(Style::Bold),
            ));
            continue;
        }
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(item) = bullet_item(trimmed) {
            let mut bullet = Rich::plain(format!("{indent}- "));
            bullet.push(format_inline(item));
            out.push(Line::Text(bullet));
            continue;
        }
        out.push(Line::Text(format_inline(line).trim_end()));
    }
    assemble(out)
}

/// One line of formatted output. Code keeps its blank lines and indentation; blank lines
/// between other lines collapse to one.
enum Line {
    Blank,
    Text(Rich),
    Code(String),
}

fn assemble(lines: Vec<Line>) -> Rich {
    let mut kept: Vec<(bool, Rich)> = Vec::new();
    let mut pending_blank = false;
    for line in lines {
        let (code, text) = match line {
            Line::Blank => {
                pending_blank = true;
                continue;
            }
            Line::Text(t) if t.text.trim().is_empty() => {
                pending_blank = true;
                continue;
            }
            Line::Text(t) => (false, t),
            Line::Code(c) => (true, Rich::plain(c)),
        };
        if pending_blank && !kept.is_empty() {
            kept.push((false, Rich::default()));
        }
        pending_blank = false;
        kept.push((code, text));
    }
    if let Some((false, first)) = kept.first_mut() {
        *first = first.trim_start();
    }
    Rich::join(kept.into_iter().map(|(_, text)| text).collect(), "\n")
}

/// An open code fence: its character, length and indentation.
#[derive(Clone, Copy)]
struct Fence {
    ch: char,
    len: usize,
    indent: usize,
}

impl Fence {
    fn open(line: &str) -> Option<Self> {
        let trimmed = line.trim_start();
        let ch = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let len = trimmed.chars().take_while(|&c| c == ch).count();
        if len < 3 || (ch == '`' && trimmed[len..].contains('`')) {
            return None;
        }
        Some(Self {
            ch,
            len,
            indent: line.len() - trimmed.len(),
        })
    }

    fn closes(self, line: &str) -> bool {
        let trimmed = line.trim();
        let len = trimmed.chars().take_while(|&c| c == self.ch).count();
        len >= self.len && trimmed[len..].trim().is_empty()
    }

    /// Removes up to the fence's own indentation from a code line, as Markdown does.
    fn dedent(self, line: &str) -> &str {
        let spaces = line
            .bytes()
            .take(self.indent)
            .take_while(|&b| b == b' ')
            .count();
        &line[spaces..]
    }
}

fn strip_atx_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    // A closing run of `#` goes only when a space sets it apart, so `# Learning C#` keeps its `#`.
    let rest = rest.trim();
    let open = rest.trim_end_matches('#');
    if open.is_empty() || open.ends_with([' ', '\t']) {
        Some(open.trim_end())
    } else {
        Some(rest)
    }
}

/// `===` under a line of text marks it as a heading; the text stays and the underline goes.
fn is_setext_underline(trimmed: &str) -> bool {
    trimmed.len() >= 2 && trimmed.bytes().all(|b| b == b'=')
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

/// The text of a `-`, `*` or `+` list item.
fn bullet_item(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))?;
    Some(rest.trim_start())
}

/// A table's delimiter row, such as `|---|:--:|`.
fn is_table_divider(trimmed: &str) -> bool {
    trimmed.contains('|')
        && table_cells(trimmed).iter().all(|c| {
            let inner = c.trim_start_matches(':').trim_end_matches(':');
            !inner.is_empty() && inner.bytes().all(|b| b == b'-')
        })
}

fn table_cells(trimmed: &str) -> Vec<String> {
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '|' => cells.push(std::mem::take(&mut cell).trim().to_string()),
            _ => cell.push(c),
        }
    }
    cells.push(cell.trim().to_string());
    cells
}

/// One table row as `- header: value, header: value`, leaving out empty cells.
fn table_row(header: &[String], cells: &[String]) -> Rich {
    let pairs: Vec<Rich> = cells
        .iter()
        .enumerate()
        .filter_map(|(idx, cell)| {
            let value = format_inline(cell).trim();
            if value.text.is_empty() {
                return None;
            }
            let key = header
                .get(idx)
                .map(|h| format_inline(h).trim())
                .unwrap_or_default();
            Some(if key.text.is_empty() {
                value
            } else {
                Rich::join(vec![key, value], ": ")
            })
        })
        .collect();
    if pairs.is_empty() {
        return Rich::default();
    }
    let mut row = Rich::plain("- ");
    row.push(Rich::join(pairs, ", "));
    row
}

/// Reads inline Markdown in one line: emphasis, strikethrough and underline markers become
/// styles, code markers go, escapes resolve, and links read as `label (url)`. URLs, `snake_case` names, math such as `2 * 3 * 4`
/// and anything left unclosed (as in a reply still streaming) stay as written.
fn format_inline(s: &str) -> Rich {
    let mut out = Rich::default();
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        let rest = &s[i..];
        match c {
            '\\' => {
                if let Some(next) = rest[1..].chars().next().filter(char::is_ascii_punctuation) {
                    out.text.push(next);
                    i += 1 + next.len_utf8();
                    continue;
                }
            }
            '`' => {
                let ticks = run_len(rest, '`');
                match code_span(rest, ticks) {
                    Some((code, used)) => {
                        out.text.push_str(code);
                        i += used;
                    }
                    None => {
                        out.text.push_str(&rest[..ticks]);
                        i += ticks;
                    }
                }
                continue;
            }
            '<' => {
                if let Some((target, used)) = autolink(rest) {
                    out.text.push_str(target);
                    i += used;
                    continue;
                }
                if let Some((inner, used)) = underline(rest) {
                    out.push(format_inline(inner).styled(Style::Underline));
                    i += used;
                    continue;
                }
            }
            '!' | '[' => {
                let open = usize::from(c == '!');
                if let Some(link) = parse_link(rest, open) {
                    out.push(link_text(link.label, link.url));
                    i += link.end;
                    continue;
                }
            }
            '*' | '_' | '~' => {
                if let Some((inner, used)) = emphasis(s, i) {
                    let mut span = format_inline(inner);
                    for style in emphasis_styles(c, run_len(rest, c)) {
                        span = span.styled(*style);
                    }
                    out.push(span);
                    i += used;
                } else {
                    // The whole run is literal, so its tail is never read as an opener.
                    let n = run_len(rest, c);
                    out.text.push_str(&rest[..n]);
                    i += n;
                }
                continue;
            }
            'h' => {
                if let Some(len) = inline_url_len(rest) {
                    out.text.push_str(&rest[..len]);
                    i += len;
                    continue;
                }
            }
            _ => {}
        }
        out.text.push(c);
        i += c.len_utf8();
    }
    out
}

/// How many times `c` repeats at the start of `s`, in bytes (`c` is ASCII).
fn run_len(s: &str, c: char) -> usize {
    s.chars().take_while(|&x| x == c).count() * c.len_utf8()
}

/// An inline code span opened by `ticks` backticks at the start of `s`: its text, with the one
/// space Markdown pads it with removed, and the bytes it takes up.
fn code_span(s: &str, ticks: usize) -> Option<(&str, usize)> {
    let body = &s[ticks..];
    let mut from = 0;
    while let Some(pos) = body[from..].find('`') {
        let start = from + pos;
        let n = run_len(&body[start..], '`');
        if n == ticks {
            let code = &body[..start];
            let code = match code.strip_prefix(' ').and_then(|c| c.strip_suffix(' ')) {
                Some(inner) if !inner.trim().is_empty() => inner,
                _ => code,
            };
            return Some((code, ticks + start + n));
        }
        from = start + n;
    }
    None
}

/// `<https://…>` or `<name@example.com>`: the address without its brackets (or `mailto:`).
fn autolink(s: &str) -> Option<(&str, usize)> {
    let end = s.find('>')?;
    let inner = &s[1..end];
    if inner.is_empty() || inner.contains(|c: char| c.is_whitespace() || c == '<') {
        return None;
    }
    let lower = inner.to_ascii_lowercase();
    if lower.starts_with("mailto:") {
        return Some((&inner[7..], end + 1));
    }
    let email = inner.contains('@') && !inner.starts_with('@') && inner.contains('.');
    (lower.starts_with("http://") || lower.starts_with("https://") || email)
        .then_some((inner, end + 1))
}

/// `<u>…</u>` in any case: the text inside and the bytes it takes up. Markdown has no underline
/// of its own, and this is how writers add one.
fn underline(s: &str) -> Option<(&str, usize)> {
    let tag = |at: usize, tag: &str| {
        s.get(at..at + tag.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(tag))
    };
    if !tag(0, "<u>") {
        return None;
    }
    let end = s
        .match_indices('<')
        .map(|(at, _)| at)
        .find(|&at| tag(at, "</u>"))?;
    let inner = &s[3..end];
    (!inner.trim().is_empty()).then_some((inner, end + 4))
}

struct Link<'a> {
    label: &'a str,
    url: &'a str,
    end: usize,
}

/// A Markdown link or image whose `[` is at `open`: its label, its destination and the byte just
/// past it. A title (`"…"` or `'…'`) is hover text, which a phone never shows, so it is left out;
/// anything else after the destination means the brackets were never a link, and they stay.
fn parse_link(s: &str, open: usize) -> Option<Link<'_>> {
    let bytes = s.as_bytes();
    if bytes.get(open) != Some(&b'[') {
        return None;
    }
    let mut i = open + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &s[open + 1..i];
    let (url, after) = link_destination(s, skip_spaces(bytes, i + 2))?;
    let mut end = skip_spaces(bytes, after);
    if end > after
        && let Some(title_end) = link_title_end(bytes, end)
    {
        end = skip_spaces(bytes, title_end);
    }
    (bytes.get(end) == Some(&b')') && !url.is_empty()).then_some(Link {
        label,
        url,
        end: end + 1,
    })
}

/// A link destination at byte `start`: `<…>`, or a run with no spaces whose parentheses
/// balance (as in `https://en.wikipedia.org/wiki/Rust_(programming_language)`). Returns the
/// destination and the byte just past it.
fn link_destination(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let escaped =
        |j: usize| bytes[j] == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation);
    let mut j = start;
    if bytes.get(start) == Some(&b'<') {
        j += 1;
        while let Some(&b) = bytes.get(j) {
            match b {
                b'>' => return Some((&s[start + 1..j], j + 1)),
                b'<' | b'\n' => return None,
                _ => j += if escaped(j) { 2 } else { 1 },
            }
        }
        return None;
    }
    let mut depth = 0usize;
    while let Some(&b) = bytes.get(j) {
        match b {
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            b'(' => depth += 1,
            _ if b.is_ascii_whitespace() || b.is_ascii_control() => break,
            _ if escaped(j) => j += 1,
            _ => {}
        }
        j += 1;
    }
    (depth == 0).then_some((&s[start..j], j))
}

/// The byte just past a link title, `"…"` or `'…'`, that starts at `start`.
fn link_title_end(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = *bytes.get(start).filter(|b| matches!(b, b'"' | b'\''))?;
    let mut j = start + 1;
    while let Some(&b) = bytes.get(j) {
        if b == quote {
            return Some(j + 1);
        }
        j += if b == b'\\' { 2 } else { 1 };
    }
    None
}

fn skip_spaces(bytes: &[u8], from: usize) -> usize {
    let spaces = bytes.get(from..).map_or(0, |rest| {
        rest.iter()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count()
    });
    from + spaces
}

/// How a link reads in plain text: `label (url)`, or the URL alone when the label is empty or
/// only repeats it, or the label alone when the link points inside the same document.
fn link_text(label: &str, url: &str) -> Rich {
    let mut label = format_inline(label).trim();
    let shown = match url.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("mailto:") => &url[7..],
        _ => url,
    };
    if url.starts_with('#') && !label.text.is_empty() {
        return label;
    }
    if label.text.is_empty() || link_target(&label.text) == link_target(shown) {
        return Rich::plain(shown);
    }
    label.push(Rich::plain(format!(" ({shown})")));
    label
}

/// A URL reduced to what a reader compares: no scheme, `www.` or trailing slash, any case.
fn link_target(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let no_scheme = ["https://", "http://", "mailto:"]
        .iter()
        .find_map(|p| lower.strip_prefix(*p))
        .unwrap_or(&lower);
    let host = no_scheme.strip_prefix("www.").unwrap_or(no_scheme);
    host.trim_end_matches('/').to_string()
}

/// An emphasis or strikethrough span opening at `i`: its inner text and the bytes it takes up.
/// It opens only where a word starts (so `snake_case` and `2*3*4` stay), on text rather than a
/// space (so `2 * 3` stays), and closes on a run of the same length that ends a word.
fn emphasis(s: &str, i: usize) -> Option<(&str, usize)> {
    let rest = &s[i..];
    let c = rest.chars().next()?;
    let n = run_len(rest, c);
    let allowed = if c == '~' {
        n == 2
    } else {
        (1..=3).contains(&n)
    };
    if !allowed || s[..i].chars().next_back().is_some_and(|p| in_word(c, p)) {
        return None;
    }
    let after = &rest[n..];
    if after.chars().next().is_none_or(char::is_whitespace) {
        return None;
    }
    let close = find_closer(after, c, n)?;
    Some((&after[..close], n + close + n))
}

/// What a run of `n` `c` means: `*` italic, `**` bold, `***` both, `~~` struck through.
fn emphasis_styles(c: char, n: usize) -> &'static [Style] {
    match (c, n) {
        ('~', _) => &[Style::Strikethrough],
        (_, 1) => &[Style::Italic],
        (_, 2) => &[Style::Bold],
        _ => &[Style::Italic, Style::Bold],
    }
}

/// Where a run of exactly `n` `c` closes the span that opened just before `s`, skipping code
/// spans, escapes and URLs (whose own `*` and `_` are never markup).
fn find_closer(s: &str, c: char, n: usize) -> Option<usize> {
    let mut j = 0;
    let mut prev: Option<char> = None;
    while let Some(ch) = s[j..].chars().next() {
        let rest = &s[j..];
        if ch == '\\' {
            let escaped = rest[1..].chars().next();
            j += 1 + escaped.map_or(0, char::len_utf8);
            prev = escaped.or(Some('\\'));
            continue;
        }
        if ch == '`' {
            let ticks = run_len(rest, '`');
            j += code_span(rest, ticks).map_or(ticks, |(_, used)| used);
            prev = Some('`');
            continue;
        }
        if ch == 'h'
            && let Some(len) = inline_url_len(rest)
        {
            j += len;
            prev = rest[..len].chars().next_back();
            continue;
        }
        if ch == c {
            let m = run_len(rest, c);
            let next = rest[m..].chars().next();
            if m == n
                && j > 0
                && prev.is_some_and(|p| !p.is_whitespace())
                && !next.is_some_and(|x| in_word(c, x))
            {
                return Some(j);
            }
            j += m;
            prev = Some(c);
            continue;
        }
        prev = Some(ch);
        j += ch.len_utf8();
    }
    None
}

/// Whether `ch` continues a word, so a `c` delimiter beside it is not markup. `_` never marks up
/// inside a word; `*` and `~` don't between ASCII letters and digits (`2*3*4`, `a~~b`) but do
/// in scripts written without spaces (`**重要**内容`).
fn in_word(c: char, ch: char) -> bool {
    if c == '_' {
        ch.is_alphanumeric()
    } else {
        ch.is_ascii_alphanumeric()
    }
}

/// Length of a bare URL at the start of `s`, up to the next space, without trailing emphasis
/// markers (in `**https://example.com**` the URL is `https://example.com`).
fn inline_url_len(s: &str) -> Option<usize> {
    let len = url_len(s)?;
    let kept = s[..len].trim_end_matches(['*', '_', '~']).len();
    (kept > scheme_len(s)?).then_some(kept)
}

/// Length of a bare `http://` or `https://` URL at the start of `s`, up to the next space.
fn url_len(s: &str) -> Option<usize> {
    let len = s.find(char::is_whitespace).unwrap_or(s.len());
    (len > scheme_len(s)?).then_some(len)
}

fn scheme_len(s: &str) -> Option<usize> {
    if s.starts_with("https://") {
        Some(8)
    } else if s.starts_with("http://") {
        Some(7)
    } else {
        None
    }
}

/// Splits plain text into messages of at most `limit` characters (16 at least). A cut prefers a
/// paragraph break, then a line break, then the end of a sentence, then a space, and leaves the
/// last message at least a quarter of `limit` long (or half the text) where it can. A URL is
/// never cut: one longer than `limit` goes out whole as its own message. Each message is
/// trimmed at its end; one that starts a new line keeps that line's indentation.
pub fn chunk_imessage(text: &str, limit: usize) -> Vec<String> {
    chunk_ranges(text, limit)
        .into_iter()
        .map(|part| text[part].to_string())
        .collect()
}

/// The byte range of each message in `text`.
fn chunk_ranges(text: &str, limit: usize) -> Vec<Range<usize>> {
    let limit = limit.max(16);
    if text.chars().count() <= limit {
        return vec![Range {
            start: 0,
            end: text.len(),
        }];
    }
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.trim().is_empty() {
        let start = text.len() - rest.len();
        if rest.chars().count() <= limit {
            out.push(start..start + rest.trim_end().len());
            break;
        }
        let cut = best_cut(rest, limit);
        let piece = rest[..cut].trim_end();
        if !piece.is_empty() {
            out.push(start..start + piece.len());
        }
        rest = resume_after_cut(&rest[cut..]);
    }
    if out.is_empty() {
        out.push(Range { start: 0, end: 0 });
    }
    out
}

/// Where the next message starts: past the spaces and line breaks at the cut, keeping the
/// indentation of the line it lands on.
fn resume_after_cut(rest: &str) -> &str {
    let body = rest.trim_start();
    let lead = &rest[..rest.len() - body.len()];
    match lead.rfind('\n') {
        Some(nl) => &rest[nl + 1..],
        None => body,
    }
}

/// Kinds of cut, most natural first.
const PARAGRAPH: usize = 0;
const LINE: usize = 1;
const SENTENCE: usize = 2;
const WORD: usize = 3;

/// Byte index to cut `s` (longer than `limit` characters) at.
fn best_cut(s: &str, limit: usize) -> usize {
    let hard = byte_at_char(s, limit);
    let urls = url_spans(s, hard);
    let total = s.chars().count();
    let min_head = limit / 4;
    let min_tail = (limit / 4).min(total / 2);
    // The rightmost cut of each kind, and the rightmost that leaves a long enough last message.
    let mut any: [Option<usize>; 4] = [None; 4];
    let mut good: [Option<usize>; 4] = [None; 4];
    let mut line_has_text = false;
    let mut prev: Option<char> = None;
    for (count, (pos, c)) in s.char_indices().enumerate() {
        if pos > hard {
            break;
        }
        let kind = match c {
            '\n' if next_line_blank(&s[pos + 1..]) => Some(PARAGRAPH),
            '\n' => Some(LINE),
            ' ' | '\t' if !line_has_text => None,
            ' ' | '\t' if ends_sentence(&s[..pos]) => Some(SENTENCE),
            ' ' | '\t' => Some(WORD),
            _ if prev.is_some_and(is_cjk_sentence_end) && !is_cjk_closer(c) => Some(SENTENCE),
            _ => None,
        };
        if c == '\n' {
            line_has_text = false;
        } else if !c.is_whitespace() {
            line_has_text = true;
        }
        prev = if is_cjk_closer(c) && prev.is_some_and(is_cjk_sentence_end) {
            prev
        } else {
            Some(c)
        };
        let Some(kind) = kind else {
            continue;
        };
        if count <= min_head || urls.iter().any(|&(a, b)| a < pos && pos < b) {
            continue;
        }
        let tail = total - count;
        any[kind] = Some(pos);
        if tail > limit || tail >= min_tail {
            good[kind] = Some(pos);
        }
    }
    if let Some(pos) = good.iter().chain(any.iter()).find_map(|p| *p) {
        return pos;
    }
    hard_cut(s, hard, &urls)
}

/// A cut with no natural place to go: never inside a URL (before it, or after the whole URL
/// when it starts the text) and never inside a character such as a multi-part emoji.
fn hard_cut(s: &str, hard: usize, urls: &[(usize, usize)]) -> usize {
    if let Some(&(start, end)) = urls.iter().find(|&&(a, b)| a < hard && hard < b) {
        return if start > 0 { start } else { end };
    }
    let mut cut = hard;
    for _ in 0..32 {
        if !splits_character(s, cut) {
            return cut;
        }
        match s[..cut].char_indices().next_back() {
            Some((prev, _)) if prev > 0 => cut = prev,
            _ => break,
        }
    }
    hard
}

/// Byte offset of the `n`th character, or the end of `s`.
fn byte_at_char(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)
}

/// Byte spans of the bare URLs that start before `scan_to`, including one written straight
/// after a word, as in `请看https://example.com`.
fn url_spans(s: &str, scan_to: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < scan_to.min(s.len()) {
        let rest = &s[i..];
        if let Some(len) = url_len(rest) {
            spans.push((i, i + len));
            i += len;
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    spans
}

fn next_line_blank(after_newline: &str) -> bool {
    after_newline
        .split('\n')
        .next()
        .is_some_and(|l| l.trim().is_empty())
}

/// Whether `head` ends a sentence: `.`, `!`, `?` or `…`, perhaps inside closing quotes or
/// brackets, and not a list number (`1.`), an initial (`J.`) or an abbreviation (`e.g.`, `Dr.`).
fn ends_sentence(head: &str) -> bool {
    let core = head.trim_end_matches(['"', '\'', ')', ']', '”', '’', '»', '*', '_']);
    match core.chars().next_back() {
        Some('!' | '?' | '…' | '‼' | '⁉') => true,
        Some('.') => {
            let start = core
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            let word = core[start..core.len() - 1].trim_start_matches(['(', '"', '\'', '“', '‘']);
            let before = core[..start].trim_end_matches([' ', '\t']);
            let list_number = (before.is_empty() || before.ends_with('\n'))
                && word.chars().all(|c| c.is_ascii_digit());
            let initial = word.chars().count() == 1 && word.chars().all(char::is_alphabetic);
            let abbreviation = matches!(
                word.to_lowercase().as_str(),
                "mr" | "mrs"
                    | "ms"
                    | "dr"
                    | "prof"
                    | "st"
                    | "jr"
                    | "sr"
                    | "vs"
                    | "approx"
                    | "fig"
                    | "inc"
                    | "ltd"
            );
            !(word.is_empty() || word.contains('.') || list_number || initial || abbreviation)
        }
        _ => false,
    }
}

fn is_cjk_sentence_end(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '．')
}

fn is_cjk_closer(c: char) -> bool {
    matches!(
        c,
        '」' | '』' | '）' | '】' | '〕' | '》' | '〉' | '”' | '’'
    )
}

/// Whether cutting at byte `i` would split one visible character: before a combining mark,
/// variation selector, skin tone, keycap or tag, after a zero-width joiner, or between the two
/// halves of a flag.
fn splits_character(s: &str, i: usize) -> bool {
    let (Some(before), Some(at)) = (s[..i].chars().next_back(), s[i..].chars().next()) else {
        return false;
    };
    if before == '\u{200D}' || extends_previous(at) {
        return true;
    }
    is_regional_indicator(at)
        && s[..i]
            .chars()
            .rev()
            .take_while(|&c| is_regional_indicator(c))
            .count()
            % 2
            == 1
}

/// Characters that belong to the one before them.
fn extends_previous(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1160..=0x11FF
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C..=0x200D
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}
