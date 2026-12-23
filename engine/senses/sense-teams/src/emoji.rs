//! Inline emoji in Bot Framework Markdown. Only the wire copy gets the Teams markup.

use pulldown_cmark::{Event, Parser, Tag};
use regex::Regex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;
use unicode_segmentation::UnicodeSegmentation;

struct Picture {
    id: &'static str,
    tones: &'static str,
    title: &'static str,
}

// Generated from Microsoft's Teams picker by ../emoji-catalogue.mjs. A hand can have
// different IDs for the default and toned pictures (e.g. like and yes).
static PICTURES: LazyLock<HashMap<&str, Picture>> = LazyLock::new(|| {
    let mut pictures = HashMap::new();
    for line in include_str!("emoji.tsv").lines() {
        let [emoji, id, tones, title] = line.split('\t').collect::<Vec<_>>()[..] else {
            unreachable!("invalid Teams emoji catalogue row")
        };
        pictures.insert(emoji, Picture { id, tones, title });
    }
    pictures
});

fn native(emoji: &str) -> Option<String> {
    if emoji.is_ascii() {
        return None;
    }
    let tone = emoji
        .char_indices()
        .nth(1)
        .filter(|(_, c)| ('🏻'..='🏿').contains(c));
    let (asset, id, suffix, title) = if let Some((at, modifier)) = tone {
        // A modifier replaces the presentation selector in e.g. ✌️ → ✌🏽.
        let mut base = emoji.to_string();
        base.remove(at);
        let picture = PICTURES.get(base.as_str()).or_else(|| {
            base.insert(at, '\u{fe0f}');
            PICTURES.get(base.as_str())
        })?;
        if picture.tones == "-" {
            return None;
        }
        // Teams numbers its -tone1…5 IDs from lightest to darkest, but the CDN
        // reserves the first image for the default and names the others _s2…_s6.
        let n = modifier as u32 - '🏻' as u32 + 1;
        (
            picture.tones,
            format!("{}-tone{n}", picture.tones),
            format!("_s{}", n + 1),
            picture.title,
        )
    } else {
        let picture = PICTURES
            .get(emoji)
            .or_else(|| PICTURES.get(emoji.strip_suffix('\u{fe0f}')?))?;
        (
            picture.id,
            picture.id.to_string(),
            String::new(),
            picture.title,
        )
    };
    Some(format!(
        r#"<span itemscope itemtype="http://schema.skype.com/Emoji" itemid="{id}"><img itemid="{id}" itemtype="http://schema.skype.com/Emoji" alt="{emoji}" title="{title}" src="https://statics.teams.cdn.office.net/evergreen-assets/personal-expressions/v2/assets/emoticons/{asset}/default/20_f{suffix}.png" width="20" height="20"></span>"#
    ))
}

#[allow(clippy::expect_used)] // Fixed patterns exercised by the connector tests.
fn pattern(s: &str) -> Regex {
    Regex::new(s).expect("valid Teams Markdown pattern")
}

static URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)\b(?:[a-z][a-z0-9+.-]*://|mailto:|www\.)[^\s<>"]+"#));
static HTML_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?is)<a\b[^>]*>.*?</a\s*>|<code\b[^>]*>.*?</code\s*>|<pre\b[^>]*>.*?</pre\s*>")
});

/// Keep the wrapper and the image together, including when an agent wrote them itself.
static NATIVE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?is)(?:<span\b[^>]*>\s*)?<img\b[^>]*schema\.skype\.com/Emoji[^>]*>(?:\s*</span\s*>)?",
    )
});

pub(crate) fn pictures(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> {
    NATIVE.find_iter(text).map(|m| m.range())
}

/// Parse the original Markdown once, before mobile formatting or chunk boundaries can
/// lose the context of an indented code block, reference link or multi-line literal.
pub(crate) fn render(text: &str, max_chars: usize, max_bytes: usize) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let parser = Parser::new(text);
    let mut protected: Vec<_> = parser
        .reference_definitions()
        .iter()
        .map(|(_, link)| link.span.clone())
        .collect();
    for (event, range) in parser.into_offset_iter() {
        if matches!(
            event,
            Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. } | Tag::HtmlBlock)
                | Event::Code(_)
                | Event::InlineHtml(_)
                | Event::Html(_)
        ) {
            protected.push(range);
        }
    }
    protected.extend(HTML_LITERAL.find_iter(text).map(|m| m.range()));
    protected.sort_unstable_by_key(|r| r.start);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for literal in protected {
        if at < literal.start {
            prose(&mut out, &text[at..literal.start], max_chars, max_bytes);
        }
        if at < literal.end {
            out.push_str(&text[at.max(literal.start)..literal.end]);
            at = literal.end;
        }
    }
    prose(&mut out, &text[at..], max_chars, max_bytes);
    Cow::Owned(out)
}

// Only look for bare URLs between Markdown constructs. A URL inside [a](url)🙂
// would otherwise swallow the closing parenthesis and the smile after it.
fn prose(out: &mut String, text: &str, max_chars: usize, max_bytes: usize) {
    let mut urls = URL.find_iter(text).peekable();
    for (at, grapheme) in text.grapheme_indices(true) {
        while urls.next_if(|url| url.end() <= at).is_some() {}
        if urls
            .peek()
            .is_none_or(|url| url.start() >= at + grapheme.len())
            && let Some(tag) = native(grapheme)
            && tag.len() <= max_bytes
            && tag.chars().count() <= max_chars
        {
            out.push_str(&tag);
        } else {
            out.push_str(grapheme);
        }
    }
}
