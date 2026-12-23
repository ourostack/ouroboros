//! Teams smileys. Teams leaves a smiley out of a message's `text` and sends a picture of it as an
//! attachment instead. Only the html copy beside them says what it is: an `<img>` whose `itemtype`
//! is `http://schema.skype.com/Emoji` (or `CustomEmoji`), with the character or the custom emoji's
//! name as its `alt` (a capture: <https://github.com/NousResearch/hermes-agent/pull/100699>). A
//! pasted picture's `itemtype` ends in `AMSImage`.

/// The tags of `html` in order, each with where it starts and ends.
fn tags(html: &str) -> impl Iterator<Item = (usize, usize, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + html[at..].find('<')?;
        at = start + html[start..].find('>')? + 1;
        Some((start, at, &html[start..at - 1]))
    })
}

fn is_tag(tag: &str, name: &str) -> bool {
    let named = tag.get(1..=name.len());
    let after = tag.as_bytes().get(name.len() + 1);
    named.is_some_and(|n| n.eq_ignore_ascii_case(name))
        && after.is_none_or(|b| b.is_ascii_whitespace() || *b == b'/')
}

/// What a smiley's tag says, or `None` for any other tag.
fn said(tag: &str) -> Option<String> {
    let kind = attr(tag, "itemtype").unwrap_or_default();
    if !is_tag(tag, "img") || !(kind.ends_with("/Emoji") || kind.ends_with("/CustomEmoji")) {
        return None;
    }
    let mut names = ["alt", "title", "itemid"].into_iter();
    let name = names.find_map(|a| attr(tag, a).filter(|name| !name.is_empty()))?;
    // A name is marked as one, so it never reads as a word they typed.
    Some(
        match name.chars().any(char::is_alphabetic) || name.is_ascii() {
            true => format!("[{name} emoji]"),
            false => name,
        },
    )
}

/// The `src` of every `<img>` in `html`.
pub(crate) fn img_srcs(html: &str) -> impl Iterator<Item = String> {
    let imgs = tags(html).filter(|(_, _, tag)| is_tag(tag, "img"));
    imgs.filter_map(|(_, _, tag)| src(tag))
}

fn src(tag: &str) -> Option<String> {
    let src = attr(tag, "src")?.replace("&amp;", "&");
    Some(src).filter(|src| !src.is_empty())
}

/// The folders the smileys of `html` are pictured in. The attachment can be another size of the
/// picture the html names (`20_f.png`, `100_f.png`), and a folder holds only one smiley's.
pub(crate) fn folders(html: &str) -> Vec<String> {
    let smileys = tags(html).filter(|(_, _, tag)| said(tag).is_some());
    let srcs = smileys.filter_map(|(_, _, tag)| src(tag));
    srcs.map(|src| folder(&src).to_string()).collect()
}

/// `url` without its file name.
pub(crate) fn folder(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit_once('/').map_or(path, |(folder, _)| folder)
}

/// `text` with the smileys of its `html` copy where they were written, or after it where the two
/// don't line up. A smiley in the message they quote is not theirs.
pub(crate) fn put_back(text: &str, html: &str) -> String {
    let mut out = String::from(text);
    let (mut written, mut last, mut quoted) = (String::new(), 0, false);
    for (start, end, tag) in tags(html) {
        if !quoted {
            written.push_str(&html[last..start]);
        }
        last = end;
        if is_tag(tag, "blockquote") {
            quoted = attr(tag, "itemtype").is_some_and(|kind| kind.ends_with("/Reply"));
        } else if is_tag(tag, "/blockquote") {
            quoted = false;
        } else if let Some(smiley) = said(tag).filter(|_| !quoted) {
            let spaced = written.ends_with(char::is_whitespace) || written.ends_with("&nbsp;");
            let (at, space) = after(&out, &written).map_or((out.len(), true), |at| (at, spaced));
            out.insert_str(at, &format!("{}{smiley}", if space { " " } else { "" }));
            written.push_str(&smiley);
        }
    }
    out
}

/// Where in `text` what `written` says ends, past any tag that closes there (a mention stays
/// whole), whatever the tags, spaces and entities in either.
fn after(text: &str, written: &str) -> Option<usize> {
    let mut said = letters(text);
    let mut end = 0;
    for (_, c) in letters(written) {
        let (at, same) = said.next()?;
        if same != c {
            return None;
        }
        end = at;
    }
    while text[end..].starts_with("</") {
        end += text[end..].find('>')? + 1;
    }
    Some(end)
}

/// The characters of `text` a reader sees, but for spaces, each with where it ends.
fn letters(text: &str) -> impl Iterator<Item = (usize, char)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let rest = &text[at..];
            let c = rest.chars().next()?;
            let (len, c) = match c {
                '<' if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/') => {
                    (rest.find('>').map_or(rest.len(), |end| end + 1), ' ')
                }
                '&' => [
                    ("&amp;", '&'),
                    ("&lt;", '<'),
                    ("&gt;", '>'),
                    ("&quot;", '"'),
                    ("&#39;", '\''),
                    ("&nbsp;", ' '),
                ]
                .into_iter()
                .find(|(entity, _)| rest.starts_with(entity))
                .map_or((1, c), |(entity, c)| (entity.len(), c)),
                _ => (c.len_utf8(), c),
            };
            at += len;
            if !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{200c}' | '\u{feff}') {
                return Some((at, c));
            }
        }
    })
}

pub(crate) fn attr(tag_orig: &str, attr: &str) -> Option<String> {
    let tag_lower = tag_orig.to_ascii_lowercase();
    let needle = format!("{attr}=");
    let mut start = 0;
    while let Some(rel) = tag_lower[start..].find(&needle) {
        let pos = start + rel;
        let boundary_ok = pos == 0 || tag_lower.as_bytes()[pos - 1].is_ascii_whitespace();
        let val_start = pos + needle.len();
        if boundary_ok && val_start < tag_orig.len() {
            let rest = &tag_orig[val_start..];
            if let Some(quoted) = rest.strip_prefix('"') {
                if let Some(end) = quoted.find('"') {
                    return Some(quoted[..end].trim().to_string());
                }
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                if let Some(end) = quoted.find('\'') {
                    return Some(quoted[..end].trim().to_string());
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                return Some(rest[..end].trim().to_string());
            }
        }
        start = val_start;
    }
    None
}
