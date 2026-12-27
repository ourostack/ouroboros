//! Secret redaction applied to logs, telemetry, hook input, errors, and outbound notices.

use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::{LazyLock, RwLock};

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

/// What stands in for the part of a link's path that lets anyone in.
pub const LINK_KEY: &str = "[REDACTED:link-key]";

/// The fewest characters of a path that count as a key. nanoid's default is 21 and 128 random bits
/// in base64 are 22; over the links in this repository and Slugger's desk, shorter is mostly names.
const SHORTEST_LINK_KEY: usize = 20;

/// A pattern written here; one that didn't compile would match nothing, and the tests would say so.
fn pattern(re: &str) -> Option<Regex> {
    Regex::new(re).ok()
}

/// A link up to its query: its address, then its path and anything after a `#`.
static LINK: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r#"(?i)\b((?:[a-z][a-z0-9+.\-]*://[^\s/?\#"'<>`\\|()]+|(?:[a-z0-9\-]+\.)+[a-z]{2,}(?::\d+)?))([/\#][^\s?"'<>`\\|()]*)"#,
    )
});

/// A link written inside another one's query, where its slashes are percent-encoded.
static LINK_INSIDE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r"(?i)\b[a-z][a-z0-9+.\-]*%(?:25)*3a%(?:25)*2f%(?:25)*2f((?:[a-z0-9._~+\-]|%(?:25)*[0-9a-f]{2})+)",
    )
});

static SLASH_INSIDE: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?i)%(?:25)*(?:2f|23|3f)"));

/// The ids of a record in a database: a UUID, a cuid or a MongoDB ObjectId.
static RECORD_ID: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r"(?i)\b(?:[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|c[j-n][a-z0-9]{23}|[0-9a-f]{24})\b",
    )
});

static HASH: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?i)\b(?:[0-9a-f]{64}|[0-9a-f]{40})\b"));

/// Where a path holds commit hashes and digests, wherever the site is.
const HASH_PLACES: &[&str] = &[
    "commit", "commits", "tree", "blob", "blobs", "raw", "sha256",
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

/// Where a record's id is the key: whoever has the link is let in.
const DOORS: &[&str] = &[
    "s", "share", "shared", "invite", "invites", "join", "link", "links", "token", "secret",
    "private", "ics", "feed", "webhook", "webhooks", "hooks", "magic", "reset", "verify",
];

/// `text` with every long random part of a link's path replaced by [`LINK_KEY`]. The rest of the
/// link stays, and so do long names, commit hashes and document ids.
pub fn hide_link_keys(text: &str) -> String {
    let (Some(link), Some(inside), Some(slash)) = (&*LINK, &*LINK_INSIDE, &*SLASH_INSIDE) else {
        return text.to_string();
    };
    let text = inside.replace_all(text, |link: &regex::Captures<'_>| {
        let (whole, rest) = (&link[0], &link[1]);
        let start = whole.len() - rest.len();
        let end = slash.find(rest).map_or(rest.len(), |s| s.start());
        let host = &rest[..end];
        format!(
            "{}{host}{}",
            &whole[..start],
            hide_in_path(host, &rest[end..], slash)
        )
    });
    let Some(plain) = pattern("[/#]") else {
        return text.into_owned();
    };
    let shown = link.replace_all(&text, |link: &regex::Captures<'_>| {
        format!("{}{}", &link[1], hide_in_path(&link[1], &link[2], &plain))
    });
    shown.into_owned()
}

/// `path` with its keys hidden, its parts parted by `slash`.
fn hide_in_path(host: &str, path: &str, slash: &Regex) -> String {
    let host = host.rsplit(['/', '@']).next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    let on = |sites: &[&str]| {
        let mut sites = sites.iter();
        sites.any(|site| {
            host.strip_suffix(site)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        })
    };
    if on(DOCUMENT_HOSTS) {
        return path.to_string();
    }
    let (mut hashes, mut door) = (on(CODE_HOSTS), false);
    let mut shown = String::new();
    let mut at = 0;
    let ends = slash.find_iter(path).map(|s| (s.start(), s.end()));
    for (end, next) in ends.chain([(path.len(), path.len())]) {
        let part = &path[at..end];
        shown.push_str(&hide_in_part(part, hashes, door));
        shown.push_str(&path[end..next]);
        let name = part.to_lowercase();
        hashes |= HASH_PLACES.contains(&name.as_str());
        door |= DOORS.contains(&name.as_str());
        at = next;
    }
    shown
}

fn hide_in_part(part: &str, hashes: bool, door: bool) -> Cow<'_, str> {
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
        left.len() >= SHORTEST_LINK_KEY && looks_random(&left)
    };
    if !decoded.split(|c| !in_key(c)).any(is_key) {
        return Cow::Borrowed(part);
    }
    if decoded != part {
        // Which encoded characters are the key's can't be told apart, so all of it goes, but for
        // what follows the link in its sentence.
        let end = part
            .trim_end_matches(|c: char| !in_key(c) && c != '%')
            .len();
        return Cow::Owned(format!("{LINK_KEY}{}", &part[end..]));
    }
    let keys = part.split(|c| !in_key(c)).filter(|run| is_key(run));
    Cow::Owned(keys.fold(part.to_string(), |shown, key| shown.replace(key, LINK_KEY)))
}

/// `part` without its percent-encoding, however many times it was encoded.
fn percent_decoded(part: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(part);
    loop {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            let code = (bytes[at] == b'%')
                .then(|| text.get(at + 1..at + 3))
                .flatten()
                .filter(|code| code.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|code| u8::from_str_radix(code, 16).ok());
            out.push(code.unwrap_or(bytes[at]));
            at += if code.is_some() { 3 } else { 1 };
        }
        if out.len() == bytes.len() {
            return text;
        }
        text = Cow::Owned(String::from_utf8_lossy(&out).into_owned());
    }
}

/// Whether `run` reads as drawn at random and not as words, a name or a number: it keeps changing
/// between small letters, capitals and digits. The shares were set on 27 December 2026 by trying
/// them on made-up keys (at 22 characters about 1 in 80 looks like a name; at 43, none of 2,000
/// did) and on the 19,108 links in this repository and Slugger's desk (143 were hidden, most of
/// them random ids).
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
    if signs * 8 >= run.len() {
        // Hyphens this often join words.
        return changes * 10 >= pairs * 3 && few_words;
    }
    // Words run together (`GettingStartedWithSwiftUI6`) change kind often too.
    let run_together = with_digit < 2 && in_words * 3 >= known * 2;
    (changes * 5 >= pairs.max(1) && !run_together) || few_words || with_digit >= 3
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
    fn long_ordinary_paths_read_normally() {
        for link in [
            "https://github.com/ourostack/ouroboros/commit/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90",
            "https://github.com/o/r/compare/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90...bd9f5ed45a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "https://raw.githubusercontent.com/o/r/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90/a/README.md",
            "https://code.example/o/r/blob/852aed40b1c2d3e4f5a60718293a4b5c6d7e8f90/src/lib.rs#L10-L20",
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
