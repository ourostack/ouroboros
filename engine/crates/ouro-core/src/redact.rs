//! Secret redaction applied to logs, telemetry, hook input, errors, and outbound notices.

use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{LazyLock, PoisonError, RwLock};

struct Pattern {
    class: &'static str,
    re: Regex,
    /// Keep capture group 1 (a key prefix such as `?token=`) and redact the rest.
    keep_prefix: bool,
}

pub struct SecretRedactor {
    patterns: Vec<Pattern>,
    vault_values: RwLock<Vec<String>>,
}

const SHORTEST_VAULT_SECRET: usize = 6;

impl std::fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretRedactor")
    }
}

impl Default for SecretRedactor {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretRedactor {
    pub fn new() -> Self {
        let specs: &[(&str, &str, bool)] = &[
            ("anthropic", r"sk-ant-[A-Za-z0-9_\-]{8,}", false),
            ("openai", r"sk-proj-[A-Za-z0-9_\-]{8,}", false),
            ("openai", r"sk-[A-Za-z0-9]{20,}", false),
            ("github", r"github_pat_[A-Za-z0-9_]{20,}", false),
            ("github", r"gh[pousr]_[A-Za-z0-9]{20,}", false),
            ("slack", r"xox[baprs]-[A-Za-z0-9\-]{10,}", false),
            ("aws", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", false),
            (
                "aws",
                r#"(?i)(aws_secret_access_key["'\s:=]+)[A-Za-z0-9/+=]{40}"#,
                true,
            ),
            ("azure", r"(?i)(AccountKey=)[A-Za-z0-9+/=]{20,}", true),
            (
                "azure",
                r"(?i)(SharedAccessSignature\s+sig=)[A-Za-z0-9%+/=]{10,}",
                true,
            ),
            (
                "jwt",
                r"eyJ[A-Za-z0-9_\-]{5,}\.eyJ[A-Za-z0-9_\-]{5,}\.[A-Za-z0-9_\-]{5,}",
                false,
            ),
            ("bearer", r"(?i)(bearer\s+)[A-Za-z0-9._~+/=\-]{8,}", true),
            (
                "url-token",
                // Stops where a shell would, so a command after a URL is never hidden with it.
                r#"(?i)([?&](?:api[_\-]?key|access[_\-]?token|token|secret|sig|key)=)[^&\s"'\\;|$`<>()]+"#,
                true,
            ),
        ];
        let patterns = specs
            .iter()
            .filter_map(|(class, re, keep_prefix)| {
                Regex::new(re).ok().map(|re| Pattern {
                    class,
                    re,
                    keep_prefix: *keep_prefix,
                })
            })
            .collect();
        Self {
            patterns,
            vault_values: RwLock::new(Vec::new()),
        }
    }

    /// Registers a secret currently held in the in-memory vault cache for exact-match scrubbing.
    pub fn add_vault_value(&self, value: &str) {
        if value.len() < SHORTEST_VAULT_SECRET {
            return;
        }
        if let Ok(mut values) = self.vault_values.write()
            && !values.iter().any(|v| v == value)
        {
            values.push(value.to_string());
            values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    pub fn clear_vault_values(&self) {
        if let Ok(mut values) = self.vault_values.write() {
            values.clear();
        }
    }

    /// Values whose shape alone says they are keys, to be hidden for good. What only stands where a
    /// key may stand ("bearer authentication", `?key=1`) has to look like one as well.
    pub fn shaped_secrets(&self, input: &str) -> Vec<String> {
        let mut found = Vec::new();
        for pattern in &self.patterns {
            for captures in pattern.re.captures_iter(input) {
                let Some(whole) = captures.get(0) else {
                    continue;
                };
                let start = if pattern.keep_prefix {
                    captures.get(1).map_or(whole.start(), |prefix| prefix.end())
                } else {
                    whole.start()
                };
                let value = &input[start..whole.end()];
                // 20: the shortest key the patterns above take without a prefix of its own.
                let keylike = value.len() >= 20
                    && value.contains(|c: char| c.is_ascii_digit())
                    && value.contains(|c: char| c.is_ascii_alphabetic());
                if matches!(pattern.class, "bearer" | "url-token") && !keylike {
                    continue;
                }
                if !found.iter().any(|v| v == value) {
                    found.push(value.to_string());
                }
            }
        }
        found
    }

    /// Reject an entire identifier rather than storing a partly redacted one.
    pub fn contains_secret(&self, input: &str) -> bool {
        let Ok(values) = self.vault_values.read() else {
            return true;
        };
        values.iter().any(|v| input.contains(v.as_str()))
            || self.patterns.iter().any(|p| p.re.is_match(input))
    }

    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_string();
        if let Ok(values) = self.vault_values.read() {
            for v in values.iter() {
                if out.contains(v.as_str()) {
                    out = out.replace(v.as_str(), "[REDACTED:vault]");
                }
            }
        }
        for p in &self.patterns {
            let class = p.class;
            out = if p.keep_prefix {
                p.re.replace_all(&out, format!("${{1}}[REDACTED:{class}]"))
                    .into_owned()
            } else {
                p.re.replace_all(&out, format!("[REDACTED:{class}]"))
                    .into_owned()
            };
        }
        out
    }

    /// `text` with each character of a secret, but for the spaces in it, replaced by one that stands
    /// in for it, or `None` when it holds no secret. Every character keeps its place, so a cut made
    /// here is the cut made in `text`, and [`Self::marked`] turns even one character of a secret
    /// into its marker. A saved secret is found however it was spaced or wrapped. With `by_line`, a
    /// secret known by how it looks has to be on one line.
    pub fn masked(&self, text: &str, by_line: bool) -> Option<String> {
        let mut class_of: Vec<Option<u32>> = Vec::new();
        let mut hide = |secret: Range<usize>, class: u32| {
            class_of.resize(text.len(), None);
            class_of[secret].fill(Some(class));
        };
        let mut from = 0;
        while from < text.len() {
            let rest = &text[from..];
            let end = rest
                .find('\n')
                .filter(|_| by_line)
                .map_or(rest.len(), |at| at + 1);
            for (class, p) in (1..).zip(&self.patterns) {
                for found in p.re.captures_iter(&rest[..end]) {
                    let whole = found.get(0).map_or(0..0, |m| m.range());
                    let prefix = found.get(1).filter(|_| p.keep_prefix);
                    let start = prefix.map_or(whole.start, |m| m.end());
                    hide(from + start..from + whole.end, class);
                }
            }
            from += end;
        }
        let values = self.vault_values.read();
        for value in values.unwrap_or_else(PoisonError::into_inner).iter() {
            for secret in places_of(value, text) {
                hide(secret, 0);
            }
        }
        if class_of.is_empty() {
            return None;
        }
        let stand_in = |(at, c): (usize, char)| match class_of[at] {
            Some(class) if !c.is_whitespace() => char::from_u32(STAND_INS + class).unwrap_or(c),
            _ => c,
        };
        Some(text.char_indices().map(stand_in).collect())
    }

    /// What [`Self::masked`] gave, or any part of it, with one `[REDACTED:...]` for each secret.
    pub fn marked(&self, masked: &str) -> String {
        let class_of = |c: char| match u32::from(c).checked_sub(STAND_INS)? {
            0 => Some("vault"),
            at => Some(self.patterns.get(at as usize - 1)?.class),
        };
        let mut out = String::with_capacity(masked.len());
        let (mut hidden, mut spaces) = (None, String::new());
        for c in masked.chars() {
            if hidden.is_some() && c.is_whitespace() {
                spaces.push(c);
                continue;
            }
            let class = class_of(c);
            if class.is_none() || class != hidden {
                out.push_str(&spaces);
                match class {
                    Some(class) => out.push_str(&format!("[REDACTED:{class}]")),
                    None => out.push(c),
                }
            }
            spaces.clear();
            hidden = class;
        }
        out + &spaces
    }

    /// [`Self::redact`] for text another session said, with the keys in its links' paths hidden too.
    /// The chat a link was sent to, and a tool that hands the agent one, use [`Self::redact`] and
    /// keep it working.
    pub fn redact_elsewhere(&self, input: &str) -> String {
        hide_link_keys(&self.redact(input))
    }

    /// `value` as one line of JSON for a person to check: secrets out, and any character that hides
    /// or reorders text written as its JSON escape. Each string is redacted before it is escaped,
    /// so a secret holding a quote or a newline is found; the line is redacted again for what only
    /// shows beside its key.
    pub fn redact_json(&self, value: &Value) -> String {
        let mut shown = String::new();
        for c in self.redact(&self.redact_value(value).to_string()).chars() {
            if hides(c) {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    shown.push_str(&format!("\\u{unit:04x}"));
                }
            } else {
                shown.push(c);
            }
        }
        shown
    }

    /// Redacts every string, including object keys' values, inside a JSON value.
    pub fn redact_value(&self, value: &Value) -> Value {
        match value {
            Value::String(s) => Value::String(self.redact(s)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|v| self.redact_value(v)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.redact_value(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

/// The first of the characters that stand in for a secret's, one for each class. They are private-use
/// characters, which no script or symbol has.
const STAND_INS: u32 = 0x10_FF00;

/// Whether a character of [`SecretRedactor::masked`] text stands in for one of a secret's.
pub fn stands_in(c: char) -> bool {
    u32::from(c) >= STAND_INS
}

/// Where `text` has `secret`, with any spaces and line breaks where the secret has some.
fn places_of(secret: &str, text: &str) -> Vec<Range<usize>> {
    if secret.trim().len() < SHORTEST_VAULT_SECRET {
        let found = text.match_indices(secret);
        return found.map(|(at, found)| at..at + found.len()).collect();
    }
    let mut words = secret.split_whitespace();
    let Some(first) = words.next() else {
        return Vec::new();
    };
    let one = first.chars().next().map_or(1, char::len_utf8);
    let (mut places, mut from) = (Vec::new(), 0);
    while let Some(at) = text[from..].find(first) {
        let start = from + at;
        let end = words.clone().try_fold(start + first.len(), |end, word| {
            let next = text[end..].trim_start();
            let at = text.len() - next.len();
            (at > end && next.starts_with(word)).then_some(at + word.len())
        });
        places.extend(end.map(|end| start..end));
        from = start + one;
    }
    places
}

/// What stands in for the part of a link's path that lets anyone in.
pub const LINK_KEY: &str = "[REDACTED:link-key]";

/// The fewest characters of a path that count as a key. nanoid's default is 21 and 128 random bits
/// in base64 are 22; over the links in this repository and Slugger's desk, shorter is mostly names.
const SHORTEST_LINK_KEY: usize = 20;

/// A pattern written here; one that didn't compile would match nothing, and the tests would say so.
fn pattern(re: &str) -> Option<Regex> {
    Regex::new(re).ok()
}

/// Where a link's address ends and its path or query starts, for the patterns below.
const ADDRESS: &str =
    r#"\b((?:[a-z][a-z0-9+.\-]*://[^\s/?\#"'<>`\\|()]+|(?:[a-z0-9\-]+\.)+[a-z]{2,}(?::\d+)?))"#;

/// A link up to its query: its address, then its path and anything after a `#`.
static LINK: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(&format!(r#"(?i){ADDRESS}([/\#][^\s?"'<>`\\|()]*)"#)));

/// A link with a query: its address, everything up to the `#` after the query, and what follows.
static AFTER_QUERY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(&format!(
        r#"(?i){ADDRESS}([^\s\#?"'<>`\\|()]*\?[^\s\#"'<>`\\|()]*)(\#[^\s"'<>`\\|()]*)"#
    ))
});

/// A link with its slashes percent-encoded, as inside another one's query: its address, then its
/// path.
static LINK_INSIDE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r"(?i)\b([a-z][a-z0-9+.\-]*(?::|%(?:25)*3a)%(?:25)*2f%(?:25)*2f[a-z0-9._\-]+(?:(?::|%(?:25)*3a)\d+)?|(?:[a-z0-9\-]+\.)+[a-z]{2,}(?:(?::|%(?:25)*3a)\d+)?)(%(?:25)*(?:2f|23)(?:[a-z0-9._~+\-]|%(?:25)*[0-9a-f]{2})*)",
    )
});

static SLASH: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"[/\#]"));
static SLASH_INSIDE: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?i)%(?:25)*(?:2f|23|3f)"));

/// The ids of a record in a database: a UUID, a cuid or a MongoDB ObjectId.
static RECORD_ID: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r"(?i)\b(?:[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|c[j-n][a-z0-9]{23}|[0-9a-f]{24})\b",
    )
});

static WORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern("[A-Z]?[a-z]{2,}|[A-Z]{2,}|[0-9]{3,}"));

static HASH: LazyLock<Option<Regex>> =
    // A diff's link adds the line: `diff-<hash>R12`, `<hash>_10_12`.
    LazyLock::new(|| pattern(r"(?i)\b(?:[0-9a-f]{64}|[0-9a-f]{40})(?:\b|[lr]\d+|_)"));

/// Where a path holds commit hashes and digests, wherever the site is.
const HASH_PLACES: &[&str] = &[
    "commit", "commits", "tree", "blob", "blobs", "compare", "diff", "diffs", "sha256",
];
const CODE_HOSTS: &[&str] = &[
    "github.com",
    "githubusercontent.com",
    "gitlab.com",
    "bitbucket.org",
];

/// Sites whose links name a document by a long random id and ask who is reading.
const DOCUMENT_HOSTS: &[&str] = &[
    "docs.google.com",
    "drive.google.com",
    "figma.com",
    "notion.so",
];

/// Where whoever has the link is let in, so even a record's id is a key.
const DOORS: &[&str] = &[
    "s",
    "share",
    "shared",
    "invite",
    "invites",
    "invitation",
    "invitations",
    "join",
    "link",
    "links",
    "token",
    "secret",
    "private",
    "calendar",
    "ics",
    "feed",
    "webhook",
    "webhooks",
    "hooks",
    "magic",
    "reset",
    "verify",
];

/// `text` with every long random part of a link's path replaced by [`LINK_KEY`]. The rest of the
/// link stays, and so do long names, commit hashes and document ids. JSON is read string by string:
/// in its text, the `n` of a newline's `\n` would join the name of the site after it.
pub fn hide_link_keys(text: &str) -> String {
    if text.trim_start().starts_with(['{', '['])
        && let Ok(value) = serde_json::from_str::<Value>(text)
    {
        let shown = hide_link_keys_in(&value);
        return match shown == value {
            true => text.to_string(),
            false => shown.to_string(),
        };
    }
    // An escape can also part what would read as one link without it, so the text is read both ways
    // and what either hides is hidden.
    let read = Reading::without_escapes(text);
    let mut keys = match read.parts.is_empty() {
        true => Vec::new(),
        false => keys_of(read),
    };
    keys.extend(keys_of(Reading::as_written(text)));
    keys.sort_by_key(|key| (key.start, key.end));
    let mut shown = String::with_capacity(text.len());
    let mut at = 0;
    for key in keys {
        if key.start >= at {
            shown.push_str(&text[at..key.start]);
            shown.push_str(LINK_KEY);
        }
        at = at.max(key.end);
    }
    shown + &text[at..]
}

/// Where the text of `read`, as it was written, has the keys of its links.
fn keys_of(mut read: Reading) -> Vec<Range<usize>> {
    let (Some(link), Some(after), Some(inside)) = (&*LINK, &*AFTER_QUERY, &*LINK_INSIDE) else {
        return Vec::new();
    };
    let (Some(slash), Some(slash_inside)) = (&*SLASH, &*SLASH_INSIDE) else {
        return Vec::new();
    };
    // Which group of a link is its path, and what parts it.
    for (links, path, slash) in [
        (inside, 2, slash_inside),
        (after, 3, slash),
        (link, 2, slash),
    ] {
        let mut keys = Vec::new();
        for found in links.captures_iter(&read.text) {
            let (Some(all), Some(path)) = (found.get(0), found.get(path)) else {
                continue;
            };
            let (before, address) = (&read.text[..all.start()], &found[1]);
            // A folder on this machine can be named like a site: `/Users/sam/notes.app/`,
            // `ada.ouro/`.
            let folder = std::ptr::eq(links, link)
                && !address.contains("://")
                && (before.ends_with('/') && !before.ends_with("//") || address.ends_with(".ouro"));
            if !folder {
                let found = keys_in_path(address, path.as_str(), slash);
                keys.extend(
                    found
                        .into_iter()
                        .map(|key| path.start() + key.start..path.start() + key.end),
                );
            }
        }
        read.hide(&keys);
    }
    let keys = read.parts.into_iter().filter(|part| part.key);
    keys.map(|part| part.written).collect()
}

/// A character as text inside other text can write it, however many times it was escaped: `\/`,
/// `\\/`, `\n` or `\u0026`.
static ESCAPE: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"\\+(?:([/nrt])|u([0-9a-fA-F]{4}))"));

/// A text as it is read, and where each part of it that was written another way came from.
struct Reading {
    text: String,
    parts: Vec<Part>,
}

/// An escaped character, or a key that [`LINK_KEY`] stands for.
struct Part {
    /// Where it is in the text as it is read.
    read: Range<usize>,
    /// Where it is in the text as it was written.
    written: Range<usize>,
    key: bool,
}

impl Reading {
    fn as_written(text: &str) -> Self {
        Self {
            text: text.to_string(),
            parts: Vec::new(),
        }
    }

    fn without_escapes(written: &str) -> Self {
        let (mut text, mut parts) = (String::with_capacity(written.len()), Vec::new());
        let mut at = 0;
        let found = ESCAPE
            .iter()
            .flat_map(|escape| escape.captures_iter(written));
        for escape in found {
            let Some(all) = escape.get(0) else { continue };
            let c = match (escape.get(1).map(|c| c.as_str()), escape.get(2)) {
                (Some("n"), _) => '\n',
                (Some("r"), _) => '\r',
                (Some("t"), _) => '\t',
                (_, Some(code)) => u32::from_str_radix(code.as_str(), 16)
                    .ok()
                    .and_then(char::from_u32)
                    // Another alphabet's letter would join the name of the site after it.
                    .filter(|c| c.is_ascii() || c.is_whitespace())
                    .unwrap_or(char::REPLACEMENT_CHARACTER),
                _ => '/',
            };
            text.push_str(&written[at..all.start()]);
            let start = text.len();
            text.push(c);
            parts.push(Part {
                read: start..text.len(),
                written: all.range(),
                key: false,
            });
            at = all.end();
        }
        text.push_str(&written[at..]);
        Self { text, parts }
    }

    /// Where `at` in the text as it is read is in the text as it was written.
    fn written_at(&self, at: usize) -> usize {
        let before = self.parts.partition_point(|part| part.read.end <= at);
        match self.parts[..before].last() {
            Some(last) => last.written.end + at - last.read.end,
            None => at,
        }
    }

    /// Puts [`LINK_KEY`] in place of each of `keys`, which are in order and apart.
    fn hide(&mut self, keys: &[Range<usize>]) {
        if keys.is_empty() {
            return;
        }
        // A key that holds one end of a marker takes all of it, or what is left of the marker would
        // stand for nothing in the text as it was written.
        let mut whole: Vec<Range<usize>> = Vec::with_capacity(keys.len());
        for key in keys {
            let mut key = key.clone();
            for at in [key.start, key.end] {
                let around = self.parts.partition_point(|part| part.read.end <= at);
                if let Some(part) = self.parts.get(around).filter(|part| part.read.start < at) {
                    key = key.start.min(part.read.start)..key.end.max(part.read.end);
                }
            }
            match whole.last_mut().filter(|last| key.start < last.end) {
                Some(last) => last.end = last.end.max(key.end),
                None => whole.push(key),
            }
        }
        let written = whole.into_iter().map(|key| Part {
            written: self.written_at(key.start)..self.written_at(key.end),
            read: key,
            key: true,
        });
        let new: Vec<Part> = written.collect();
        let mut text = String::with_capacity(self.text.len());
        let mut parts = Vec::with_capacity(self.parts.len() + new.len());
        let mut left = std::mem::take(&mut self.parts).into_iter().peekable();
        let mut at = 0;
        for mut key in new {
            while let Some(mut part) = left.next_if(|part| part.read.start < key.read.start) {
                let start = text.len() + part.read.start - at;
                part.read = start..start + part.read.len();
                parts.push(part);
            }
            while left
                .next_if(|part| part.read.start < key.read.end)
                .is_some()
            {}
            text.push_str(&self.text[at..key.read.start]);
            at = key.read.end;
            let start = text.len();
            text.push_str(LINK_KEY);
            key.read = start..text.len();
            parts.push(key);
        }
        for mut part in left {
            let start = text.len() + part.read.start - at;
            part.read = start..start + part.read.len();
            parts.push(part);
        }
        text.push_str(&self.text[at..]);
        (self.text, self.parts) = (text, parts);
    }

    /// Where the last link that has a scheme starts in the text as it was written.
    fn last_link(&self) -> Option<usize> {
        let before = &self.text[..self.text.rfind("://")?];
        let link = before.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        Some(self.written_at(link.len()))
    }
}

/// The first `chars` characters of `text`, or fewer so that no link's key is cut: what is left of
/// one can be too short for [`hide_link_keys`] to know.
pub fn cut_before_key(text: &str, chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(chars) else {
        return text;
    };
    let start = text[..end]
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let word = text[start..].split(char::is_whitespace).next();
    // Whole JSON would come back written another way.
    let word = word.unwrap_or_default().trim_start_matches(['{', '[']);
    let at = word.as_ptr() as usize - text.as_ptr() as usize;
    let Some(kept) = text.get(at..end) else {
        return &text[..end];
    };
    let (whole, shown) = (hide_link_keys(word), hide_link_keys(kept));
    if whole.starts_with(&shown) {
        return &text[..end];
    }
    // From where the two part, `shown` is a key that is no longer known for one.
    let same = whole.chars().zip(shown.chars()).take_while(|(a, b)| a == b);
    let same = same.map(|(c, _)| c.len_utf8()).sum::<usize>();
    let left = kept.strip_suffix(&shown[same..]).map_or(0, str::len);
    // Links joined by commas read as one, so what follows the cut can change how earlier ones read.
    let link = Reading::without_escapes(kept).last_link().unwrap_or(0);
    let left = left.max(link);
    &text[..at + left]
}

/// `value` with [`hide_link_keys`] applied to every string in it, names included.
pub fn hide_link_keys_in(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(hide_link_keys(s)),
        Value::Array(items) => Value::Array(items.iter().map(hide_link_keys_in).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (hide_link_keys(k), hide_link_keys_in(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Where the keys in `path` are, its parts parted by `slash`. `address` is what the link has before
/// its path.
fn keys_in_path(address: &str, path: &str, slash: &Regex) -> Vec<Range<usize>> {
    let mut keys = Vec::new();
    let address = percent_decoded(address);
    let host = address.rsplit(['/', '@']).next().unwrap_or(&address);
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    let on = |sites: &[&str]| {
        let mut sites = sites.iter();
        sites.any(|site| {
            host.strip_suffix(site)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        })
    };
    if on(DOCUMENT_HOSTS) {
        return keys;
    }
    let is_door = |name: &str| DOORS.contains(&name.to_lowercase().as_str());
    // `share.example/<id>`, `/join/<id>` and `/<id>/feed.ics` all let someone in.
    let door = host.split('.').next().is_some_and(is_door)
        || slash.split(path).any(|part| part.split('.').any(is_door));
    let (mut hashes, mut behind_door) = (on(CODE_HOSTS), false);
    let mut at = 0;
    let ends = slash.find_iter(path).map(|s| (s.start(), s.end()));
    for (end, next) in ends.chain([(path.len(), path.len())]) {
        let part = &path[at..end];
        let found = keys_in_part(part, hashes, door, behind_door);
        keys.extend(found.into_iter().map(|key| at + key.start..at + key.end));
        hashes |= HASH_PLACES.contains(&part.to_lowercase().as_str());
        behind_door = is_door(part);
        at = next;
    }
    keys
}

/// `door` is whether the link lets someone in, and `behind_door` whether what says so is right
/// before `part`, where even a run of letters that could be a name is a key.
fn keys_in_part(part: &str, hashes: bool, door: bool, behind_door: bool) -> Vec<Range<usize>> {
    let in_key = |c: char| c.is_ascii_alphanumeric() || "-_+/=".contains(c);
    let decoded = percent_decoded(part);
    let is_key = |run: &str| {
        let mut left = Cow::Borrowed(run);
        for (named, id) in [
            (!door, &*RECORD_ID),
            (hashes || part.starts_with("sha256:"), &*HASH),
        ] {
            if let Some(id) = id.as_ref().filter(|_| named) {
                left = Cow::Owned(id.replace_all(&left, "").into_owned());
            }
        }
        let one_run = || behind_door && left.chars().all(|c| c.is_ascii_alphanumeric());
        left.len() >= SHORTEST_LINK_KEY && (one_run() || looks_random(&left))
    };
    if !decoded.split(|c| !in_key(c)).any(is_key) {
        return Vec::new();
    }
    if decoded != part {
        // Which encoded characters are the key's can't be told apart, so all of it goes, but for
        // what follows the link in its sentence.
        let end = part
            .trim_end_matches(|c: char| !in_key(c) && c != '%')
            .len();
        return std::iter::once(0..end).collect();
    }
    let (mut keys, mut at) = (Vec::new(), 0);
    for piece in part.split_inclusive(|c| !in_key(c)) {
        let run = piece.trim_end_matches(|c| !in_key(c));
        if is_key(run) {
            keys.push(at..at + run.len());
        }
        at += piece.len();
    }
    keys
}

/// `part` without its percent-encoding, however many times it was encoded: `%252541` is `A`.
fn percent_decoded(part: &str) -> Cow<'_, str> {
    if !part.contains('%') {
        return Cow::Borrowed(part);
    }
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let mut code = at + 1;
        while bytes[at] == b'%' && bytes[code..].starts_with(b"25") {
            code += 2;
        }
        let byte = (bytes[at] == b'%')
            .then(|| part.get(code..code + 2))
            .flatten()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(byte.unwrap_or(bytes[at]));
        at = if byte.is_some() { code + 2 } else { code };
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Whether `run` reads as drawn at random and not as words, a name or a number: it keeps changing
/// between small letters, capitals and digits. The shares were set on 27 December 2026 by trying
/// them on made-up keys and on the 19,108 links in this repository and Slugger's desk. At 22
/// characters about 1 key in 100 looks like a name, 1 in 20 when it is all letters; at 43, about
/// 1 in 2,000 and 1 in 100. Of the links, 143 were hidden, most of them random ids.
fn looks_random(run: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Small,
        Capital,
        Digit,
    }
    let kinds: Vec<Option<Kind>> = run
        .chars()
        .map(|c| match c {
            'a'..='z' => Some(Kind::Small),
            'A'..='Z' => Some(Kind::Capital),
            '0'..='9' => Some(Kind::Digit),
            _ => None,
        })
        .collect();
    let (mut pairs, mut changes, mut with_digit) = (0, 0, 0);
    for pair in kinds.windows(2) {
        let [Some(a), Some(b)] = pair else { continue };
        pairs += 1;
        // A capital opens a word.
        changes += usize::from(a != b && (*a, *b) != (Kind::Capital, Kind::Small));
        with_digit += usize::from((*a == Kind::Digit) != (*b == Kind::Digit));
    }
    let signs = kinds.iter().filter(|k| k.is_none()).count();
    let known = kinds.len() - signs;
    // Three or more of a kind in a row, are a word or a number.
    let mut in_words = 0;
    for same in kinds.chunk_by(|a, b| a == b) {
        if same[0].is_some() && same.len() >= 3 {
            in_words += same.len();
        }
    }
    let letters = kinds
        .iter()
        .any(|k| matches!(k, Some(Kind::Small | Kind::Capital)));
    let few_words = letters && in_words * 2 < known;
    let few_changes = changes * 5 < pairs.max(1);
    if signs * 8 >= run.len() {
        // Hyphens this often join words.
        return changes * 10 >= pairs * 3 && few_words;
    }
    if few_words || with_digit >= 3 {
        return true;
    }
    // Words run together (`GettingStartedWithSwiftUI6`) change kind often too, but a word can be
    // said: it has a vowel.
    if with_digit < 2 && kinds.contains(&Some(Kind::Small)) && kinds.contains(&Some(Kind::Capital))
    {
        return said(run) * 4 < known * 3;
    }
    !few_changes && !(with_digit < 2 && in_words * 3 >= known * 2)
}

/// How many characters of `run` are in words that can be said, or in numbers.
fn said(run: &str) -> usize {
    let Some(word) = &*WORD else { return 0 };
    let words = word.find_iter(run).map(|w| w.as_str());
    let vowel = |c: char| "aeiouyAEIOUY".contains(c) || c.is_ascii_digit();
    words.filter(|w| w.contains(vowel)).map(str::len).sum()
}

/// Whether `c` is invisible, a blank other than a space, or reorders the text around it.
fn hides(c: char) -> bool {
    matches!(c,
        '\u{7f}'..='\u{a0}' | '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}'
        | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{2000}'..='\u{200f}'
        | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}' | '\u{2800}' | '\u{3000}' | '\u{3164}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(test)]
mod redact_json_tests {
    use super::*;

    #[test]
    fn a_character_that_hides_or_reorders_text_is_written_out() {
        let call = serde_json::json!({"command": "a\u{202e}b\u{e0061}c\u{9b}d\u{a0}e é 👍"});
        let shown = SecretRedactor::new().redact_json(&call);
        assert_eq!(
            shown,
            r#"{"command":"a\u202eb\udb40\udc61c\u009bd\u00a0e é 👍"}"#
        );
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), call);
    }
}

#[cfg(test)]
mod masked_tests {
    use super::*;

    /// Any part of `text`, as it reads once its secrets are out.
    fn parts(redactor: &SecretRedactor, text: &str) -> Vec<String> {
        let masked = redactor.masked(text, true).unwrap();
        let masked: Vec<char> = masked.chars().collect();
        assert_eq!(masked.len(), text.chars().count());
        let part = |(from, to): (usize, usize)| {
            redactor.marked(&masked[from..to].iter().collect::<String>())
        };
        let from = (0..masked.len()).map(|from| (from, masked.len()));
        from.chain((1..=masked.len()).map(|to| (0, to)))
            .map(part)
            .collect()
    }

    #[test]
    fn no_cut_leaves_part_of_a_secret_however_it_is_spaced() {
        let redactor = SecretRedactor::new();
        redactor.add_vault_value("zebra quartz 77-kelp");
        for secret in ["zebra quartz 77-kelp", "zebra\n  quartz\t77-kelp"] {
            let text = format!("Jordan's 鍵 is {secret} today");
            let parts = parts(&redactor, &text);
            assert_eq!(parts[0], "Jordan's 鍵 is [REDACTED:vault] today");
            for part in parts {
                for piece in ["ze", "ra", "qu", "tz", "77", "kelp", "lp"] {
                    assert!(!part.contains(piece), "{part}");
                }
            }
        }
        let key = "sk-ant-MADEUPzzzz9999";
        for part in parts(&redactor, &format!("the key {key} was pasted")) {
            assert!(!part.contains("sk-") && !part.contains("99"), "{part}");
        }
    }

    #[test]
    fn what_only_looks_like_a_saved_secret_stays() {
        let redactor = SecretRedactor::new();
        redactor.add_vault_value("aa aab-made-up");
        redactor.add_vault_value(" ab   ");
        assert_eq!(
            redactor.masked("zebra ab, aa, aab and [REDACTED:vault]", true),
            None
        );
        // The bearer of a line's end isn't the next line's.
        assert_eq!(
            redactor.masked("Sam is the bearer\numbrellas stay", true),
            None
        );
        assert!(redactor.masked("bearer\nmade-up-token", false).is_some());
        // A false start doesn't hide the real one after it.
        let masked = redactor.masked("aa aa aab-made-up", true).unwrap();
        assert_eq!(redactor.marked(&masked), "aa [REDACTED:vault]");
    }
}

#[cfg(test)]
mod link_key_tests {
    use super::*;

    // Made up: none of these opens anything.
    const KEY: &str = "q7Zt0VbX-3nLrK9dYwP2_mHs5GfTcJ8uEaR4iNoB1xQ";
    const HEX_KEY: &str = "9f3b07c2e85d41a6b07e2c94d1f8365a7be02d94c61f5a38e7b20c9d4f1683ae";

    #[test]
    fn a_long_random_part_of_a_links_path_is_hidden_and_the_rest_stays() {
        for (link, shown) in [
            (
                format!("https://plans.example/s/{KEY}"),
                "https://plans.example/s/KEY",
            ),
            (
                format!("See https://plans.example/s/{KEY}/week?day=2#top, ok"),
                "See https://plans.example/s/KEY/week?day=2#top, ok",
            ),
            (
                format!("[plan](https://plans.example/{KEY})."),
                "[plan](https://plans.example/KEY).",
            ),
            (
                format!("**webcal://plans.example/{KEY}.ics**"),
                "**webcal://plans.example/KEY.ics**",
            ),
            (
                format!("http://localhost:3000/join/{HEX_KEY}"),
                "http://localhost:3000/join/KEY",
            ),
            (format!("plans.example/s/{KEY}"), "plans.example/s/KEY"),
            (
                format!("https://plans.example/#/invite/{KEY}"),
                "https://plans.example/#/invite/KEY",
            ),
            (
                "https://plans.example/share/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35".into(),
                "https://plans.example/share/KEY",
            ),
            (
                format!("https://plans.example/a?b=1#{KEY}"),
                "https://plans.example/a?b=1#KEY",
            ),
            (
                "https://plans.example/invitations/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35".into(),
                "https://plans.example/invitations/KEY",
            ),
            (
                "https://plans.example/u/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35/feed.ics".into(),
                "https://plans.example/u/KEY/feed.ics",
            ),
            (
                "https://share.example/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35".into(),
                "https://share.example/KEY",
            ),
            (
                format!("https://paste.example/raw/{HEX_KEY}"),
                "https://paste.example/raw/KEY",
            ),
            (
                "https://plans.example/join/qwhzkvmxtrbnplsdgfcj".into(),
                "https://plans.example/join/KEY",
            ),
            (
                "https://plans.example/QxZbTrkWmNvPqLsHdGfKtB".into(),
                "https://plans.example/KEY",
            ),
            (
                format!("https://go.example/?to=https://plans.example/s/{KEY}&x=1"),
                "https://go.example/?to=https://plans.example/s/KEY&x=1",
            ),
        ] {
            let shown = shown.replace("KEY", LINK_KEY);
            assert_eq!(hide_link_keys(&link), shown);
            assert_eq!(
                hide_link_keys(&shown),
                shown,
                "a second pass changes nothing"
            );
        }
    }

    #[test]
    fn a_percent_encoded_key_is_hidden_too() {
        let every: String = KEY.bytes().map(|b| format!("%{b:02X}")).collect();
        let twice = every.replace('%', "%25");
        let base64 = "q7Zt0VbX%2B3nLrK9dYwP2%2FmHs5GfTcJ8uEaR4iNoB1xQ%3D";
        for key in [every.as_str(), &twice, base64] {
            assert_eq!(
                hide_link_keys(&format!("Here: https://plans.example/s/{key}, ok")),
                format!("Here: https://plans.example/s/{LINK_KEY}, ok")
            );
        }
        assert_eq!(
            hide_link_keys(&format!(
                "https://go.example/?to=https%3A%2F%2Fplans.example%2Fs%2F{KEY}%2Fweek&x=1"
            )),
            format!(
                "https://go.example/?to=https%3A%2F%2Fplans.example%2Fs%2F{LINK_KEY}%2Fweek&x=1"
            )
        );
    }

    #[test]
    fn a_link_with_only_its_slashes_encoded_loses_its_key() {
        for start in [
            "https://go.example/?u=https:%2F%2Fplans.example%2Fs%2F",
            "https://go.example/?u=plans.example%2Fs%2F",
            "https://plans.example%2Fs%2F",
            "https%253A%252F%252Fplans.example%253A8080%252Fs%252F",
        ] {
            assert_eq!(
                hide_link_keys(&format!("{start}{KEY}")),
                format!("{start}{LINK_KEY}")
            );
        }
        let commit =
            "https%3A%2F%2Fgithub.com%2Fo%2Fr%2Fpull%2F852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90";
        assert_eq!(hide_link_keys(commit), commit);
    }

    #[test]
    fn a_cut_never_leaves_part_of_a_links_key() {
        let link = format!("https://plans.example/s/{KEY}");
        for text in [
            format!("Jordan's 計画 is at {link} until Friday"),
            format!("Subscribe to {link}/feed.ics today"),
            format!("{link},{link},{link}"),
            format!("{{\"a\":\"{link}\",\"b\":\"{link}\"}}"),
            format!("{link},{link}").replace('/', r"\/"),
            format!("Said {{\"a\":\"{link}\"}}").replace('/', r"\\/"),
            format!(r"See https:\u002F\u002Fplans.example\u002Fa#b\u003D1\u0026{KEY}\u0026c"),
        ] {
            // Read as text, not as JSON, which a cut no longer is.
            let hidden = text.replace(KEY, LINK_KEY);
            for chars in 0..text.chars().count() {
                let cut = cut_before_key(&text, chars);
                assert!(text.starts_with(cut) && cut.chars().count() <= chars);
                for end in ["...", "…"] {
                    let shown = hide_link_keys(&format!("{cut}{end}"));
                    let shown = shown.strip_suffix(end).unwrap_or(&shown);
                    assert!(hidden.starts_with(shown), "{chars}: {shown}");
                }
                assert!(cut.chars().count() + KEY.len() + 10 > chars, "{cut}");
            }
            assert_eq!(cut_before_key(&text, 500), text);
        }
        // A record's id reads as a key once it is cut.
        let record = "https://app.example/items/3f2b8c1e-9d47-4a6b-8e21-5c7d9a0b3e64";
        for text in [
            [record; 4].join(","),
            format!("{record},{record},https://app.example/share/{KEY}"),
        ] {
            for chars in 0..text.len() {
                let cut = cut_before_key(&text, chars);
                assert!(
                    cut.len() + record.len() + KEY.len() >= chars,
                    "{chars}: {cut}"
                );
            }
        }
    }

    /// A message can be long, and somebody else writes it.
    #[test]
    fn a_long_run_of_encoding_is_read_once() {
        let long = format!("https://plans.example/{}41", "%25".repeat(10_000));
        assert_eq!(hide_link_keys(&long), long);
        assert_eq!(percent_decoded("%252541%zz%25%"), "A%zz%%");
    }

    #[test]
    fn long_ordinary_paths_read_normally() {
        for link in [
            "https://github.com/ourostack/ouroboros/commit/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90",
            "https://github.com/o/r/compare/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90...bd9f5ed45a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "https://raw.githubusercontent.com/o/r/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90/a/README.md",
            "https://code.example/o/r/blob/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90/src/lib.rs#L10-L20",
            "https://github.com/o/r/pull/5/files#diff-9f3b07c2e85d41a6b07e2c94d1f8365a7be02d94c61f5a38e7b20c9d4f1683aeR12",
            "https://code.example/o/r/compare/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90...bd9f5ed45a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "https://code.example/o/r/diffs#852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90_10_12",
            "ada.ouro/state/9f3b07c2e85d41a6b07e2c94d1f8365a.json",
            "/Users/sam/notes.app/9f3b07c2e85d41a6b07e2c94d1f8365a.json",
            "https://docs.example/RecipeDialogAddToShoppingList",
            "https://docs.google.com/document/d/1q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQd7/edit",
            "https://notes.example/pages/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35",
            "https://meals.example/recipes/cmuj4x2k90001abcd7f3h1z9q",
            "https://news.example/2026/12/27/how-to-roast-a-chicken-in-90-minutes-or-less",
            "https://docs.example/GettingStartedWithSwiftUI6/InstallingOnMacOS27.html",
            "https://files.example/Meeting%20notes%20for%20Tuesday%2022%20December%202026.pdf",
            "https://ja.example/wiki/%E6%97%A5%E6%9C%AC%E8%AA%9E%E3%81%AE%E8%A8%98%E4%BA%8B",
            "https://social.example/status/1871234567890123456",
            "crates/ouro-daemon/src/proprioception/now_board.rs",
        ] {
            assert_eq!(hide_link_keys(link), link);
        }
    }

    /// A record holds its body as JSON text, so a row of them is JSON inside JSON.
    #[test]
    fn json_is_read_string_by_string() {
        let doc = "docs.google.com/document/d/1q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQd7/edit";
        let said = |key: &str| format!("Two links:\n{doc}\nplans.example/s/{key}");
        let row = |key: &str| {
            let body = serde_json::json!({"text": said(key)}).to_string();
            serde_json::json!({"rows": [[1, body]]}).to_string()
        };
        assert_eq!(hide_link_keys(&row(KEY)), row(LINK_KEY));
        let spaced = format!("{{ \"text\": \"\\n{doc}\" }}");
        assert_eq!(hide_link_keys(&spaced), spaced);
    }

    /// `text` with each of `chars` escaped `depth` times, as JSON writers do.
    fn escaped(text: &str, chars: &str, depth: usize, capitals: bool) -> String {
        let slashes = "\\".repeat(depth);
        let one = |c: char| match (chars.contains(c), capitals) {
            (false, _) => c.to_string(),
            (true, true) => format!("{slashes}u{:04X}", u32::from(c)),
            (true, false) => format!("{slashes}u{:04x}", u32::from(c)),
        };
        text.chars().map(one).collect()
    }

    /// A tool's reply can quote JSON in a sentence, and JSON can hold more of it as text.
    #[test]
    fn a_link_reads_the_same_however_it_was_escaped() {
        let doc = "docs.google.com/document/d/1q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQd7/edit";
        let id = "3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35";
        let base64 = "q7Zt0VbX3nLr+K9dYwP2mHs5GfTc+J8uEaR4iNoB1xQ=";
        let hides = [
            "It said {\"url\":\"https://plans.example/s/KEY\"} and stopped",
            r#"It said {\"url\":\"https://plans.example/s/KEY\",\"n\":1}"#,
            r"Two: https://plans.example/s/KEY\nplans.example/s/KEY/week\nand a/b",
            "webcal://plans.example/KEY.ics, plans.example/s/KEY/week?day=2#top",
            "See //plans.example/s/KEY",
            "https://plans.example/a?b=1&c=/d#/invite/KEY",
            "https://plans.example/#room=a&key=KEY&c=1",
            "https://plans.example/a?b=1#room=a&key=KEY",
            "https://plans.example/a&b/s/KEY",
            "https://plans.example/a+b/s/KEY",
            "https://plans.example/a?q=a+b#KEY",
            "https://go.example/?to=https://plans.example/s/KEY&x=1",
            "https://sam:pw@plans.example:8080/s/KEY",
        ];
        let hides = hides.iter().flat_map(|text| {
            [KEY, base64].map(|key| (text.replace("KEY", key), text.replace("KEY", LINK_KEY)))
        });
        let keeps = [
            format!("Read https://{doc}"),
            "https://github.com/o/r/commit/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90".to_string(),
            "/Users/sam/notes.app/9f3b07c2e85d41a6b07e2c94d1f8365a.json".to_string(),
            format!("https://notes.example/pages/{id}"),
        ];
        let door = format!("https://share.example/{id}");
        let door = (door.clone(), door.replace(id, LINK_KEY));
        for (text, shown) in hides.chain(keeps.map(|k| (k.clone(), k))).chain([door]) {
            // `key=KEY` is one run, so the key's name goes with it.
            let shown = match hide_link_keys(&text) {
                plain if plain.contains(LINK_KEY) && shown.contains("key=") => plain,
                plain => {
                    assert_eq!(plain, shown);
                    plain
                }
            };
            assert!(!shown.contains(KEY) && !shown.contains(base64), "{shown}");
            for some in 1..16 {
                let chars = "/&=+".chars().enumerate();
                let chars = chars.filter(|(at, _)| some & (1 << at) != 0);
                let chars: String = chars.map(|(_, c)| c).collect();
                for (depth, capitals) in [(1, true), (2, false), (4, true)] {
                    let write = |text: &str| escaped(text, &chars, depth, capitals);
                    let hidden = hide_link_keys(&write(&text));
                    assert_eq!(hidden, write(&shown), "{chars}");
                    assert_eq!(hide_link_keys(&hidden), hidden);
                    // `key=` names a secret, so that one is hidden everywhere.
                    if !text.contains("key=") {
                        assert_eq!(SecretRedactor::new().redact(&write(&text)), write(&text));
                    }
                }
            }
            for slash in [r"\/", r"\\/", r"\\\\/"] {
                let hidden = hide_link_keys(&text.replace('/', slash));
                assert_eq!(hidden, shown.replace('/', slash));
            }
        }
    }

    /// `text` with every character outside ASCII escaped `depth` times.
    fn letters_escaped(text: &str, depth: usize) -> String {
        let slashes = "\\".repeat(depth);
        let one = |c: char| match c.is_ascii() {
            true => c.to_string(),
            false => {
                let units = c.encode_utf16(&mut [0; 2]).to_vec();
                let units = units.iter().map(|unit| format!("{slashes}u{unit:04x}"));
                units.collect()
            }
        };
        text.chars().map(one).collect()
    }

    #[test]
    fn a_link_beside_an_escaped_letter_or_sign_loses_its_key() {
        for text in [
            "https://plans.example/é/s/KEY",
            "A/B测试https://plans.example/s/KEY",
            "A/B测试：plans.example/s/KEY",
            "😀plans.example/s/KEY",
            "計画plans.example/s/KEY",
            "/計画plans.example/s/KEY",
            "12/31に計画plans.example/s/KEY",
            "/Users/sam/notes.md、plans.example/s/KEY",
            "/invite—plans.example/s/KEY",
            "/start👉plans.example/s/KEY",
            "/Users/sam/Bücher.app/a.md,https://plans.example/s/KEY",
            "/Users/sam/Bücher.app/a.md、https://plans.example/s/KEY",
        ] {
            for depth in [1, 2] {
                for slash in ["/", r"\/", r"\u002F"] {
                    let text = letters_escaped(text, depth).replace('/', slash);
                    let shown = hide_link_keys(&text.replace("KEY", KEY));
                    assert_eq!(shown, text.replace("KEY", LINK_KEY));
                }
            }
        }
        let folder = "/Users/sören/notes.app/9f3b07c2e85d41a6b07e2c94d1f8365a.json";
        for depth in [1, 2] {
            for slash in ["/", r"\/", r"\u002F"] {
                let folder = letters_escaped(folder, depth).replace('/', slash);
                assert_eq!(hide_link_keys(&folder), folder);
            }
        }
    }

    /// Without its escapes, each of these is one link to a place whose long ids stay.
    #[test]
    fn an_escaped_sign_still_parts_two_links() {
        for first in [
            "https://docs.google.com/document/d/abc/edit",
            "https://github.com/o/r/pull/5",
            "/Users/sam/notes.app/a.md",
            "ada.ouro/a.md",
        ] {
            for sign in [r"\u3001", r"\u2014", r"\u0026", r"\u0026u=", r"\u003D"] {
                for sign in [sign.to_string(), format!(r"\{sign}")] {
                    for link in ["https://plans.example/s/", "https://paste.example/raw/"] {
                        for key in [KEY, HEX_KEY] {
                            let shown = hide_link_keys(&format!("{first}{sign}{link}{key}"));
                            assert_eq!(shown, format!("{first}{sign}{link}{LINK_KEY}"));
                        }
                    }
                }
            }
        }
    }

    /// Without its escapes, the first link's key runs on into the second link.
    #[test]
    fn a_key_hidden_in_one_link_never_shows_the_next_ones() {
        for first in [
            format!("https://gitlab.com/cb#state={KEY}%3D"),
            format!("https://github.com/o/r/pull/5#{KEY}"),
            format!("https://ci.example/commit/{KEY}"),
            format!("https://ci.example/commit/{KEY}%20"),
        ] {
            for sign in [
                r"\u0026u=",
                r"\u003D",
                r"\\u002B",
                r"\u002D",
                r"\\u3001",
                r"\u2014",
            ] {
                for link in [
                    "https://plans.example/s/",
                    "plans.example/s/",
                    "https://paste.example/raw/",
                ] {
                    let text = format!("{first}{sign}{link}{HEX_KEY}");
                    for cut in (0..text.len()).step_by(7).chain([text.len()]) {
                        let shown = hide_link_keys(&format!("{}…", cut_before_key(&text, cut)));
                        for key in [KEY, HEX_KEY] {
                            assert!(!shown.contains(&key[..6]), "{cut}: {shown}");
                        }
                    }
                    let shown = hide_link_keys(&text);
                    let place = link.split_once("example").unwrap().1;
                    assert!(shown.ends_with(&format!("{place}{LINK_KEY}")), "{shown}");
                    assert_eq!(hide_link_keys(&shown), shown);
                }
            }
        }
    }

    /// The first link's key ends with a link whose own key was hidden before it.
    #[test]
    fn a_key_around_a_hidden_one_never_moves_the_ones_after_it() {
        let inside = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9T0u1V";
        let last = "Zx8Wv7Ut6Sr5Qp4On3Ml2Kj1Ih0Gf9Ed8Cb7Az6Yx5W";
        let link = format!("https%3A%2F%2Fplans.example%2Fs%2F{inside}");
        let first = format!("https://go.example/?a=1#{KEY},{link}");
        for first in [
            format!("https://go.example/cb?a=1#state={KEY}%3D&next={link}"),
            format!("{first} {first}"),
            first,
        ] {
            for between in [" ", "\n", "、"] {
                for after in ["", "/week", "。", "\n", " 。 ok"] {
                    let text = format!("{first}{between}https://plans.example/s/{last}{after}");
                    let shown = hide_link_keys(&text);
                    if between != "、" {
                        let end = format!("{between}https://plans.example/s/{LINK_KEY}{after}");
                        assert!(shown.ends_with(&end), "{shown}");
                    }
                    assert_eq!(hide_link_keys(&shown), shown);
                    for text in [text.clone(), escaped(&text, "/&=", 1, false)] {
                        for cut in (0..text.len()).step_by(7).chain([text.len()]) {
                            let shown = hide_link_keys(&format!("{}…", cut_before_key(&text, cut)));
                            for key in [KEY, inside, last] {
                                assert!(!shown.contains(&key[..6]), "{cut}: {shown}");
                                assert!(!shown.contains(&key[key.len() - 6..]), "{cut}: {shown}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_link_reads_the_same_after_an_escaped_character() {
        let key = format!("plans.example/s/{KEY}");
        for link in [
            "https://figma.com/file/1q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQd7",
            "https://share.example/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35",
            "share.example/3f2b8c1e-5d47-4a90-b6e2-71c09d8f4a35",
            "ada.ouro/state/9f3b07c2e85d41a6b07e2c94d1f8365a.json",
            &format!("https://{key}"),
            &key,
        ] {
            for before in [
                r"\u0022",
                r"\u0027",
                r"\u003c",
                r"\u003E",
                r"\u0026",
                r"\u003d",
                r"\u000a",
                r"\n",
                r"\\t",
                r"\\u0026",
                r"\u8a08",
                r"\ud83d\ude00",
            ] {
                let shown = hide_link_keys(&format!("a{before}{link}"));
                assert_eq!(shown, format!("a{before}{}", hide_link_keys(link)));
            }
        }
    }

    #[test]
    fn only_what_another_session_reads_loses_the_key() {
        let link = format!("https://plans.example/s/{KEY}?token=abc");
        let redactor = SecretRedactor::new();
        assert!(redactor.redact(&link).contains(KEY));
        assert_eq!(
            redactor.redact_elsewhere(&link),
            format!("https://plans.example/s/{LINK_KEY}?token=[REDACTED:url-token]")
        );
    }
}
