//! Markdown-safe splitting: never cuts inside a code fence without closing and reopening it,
//! prefers paragraph then line then word boundaries, and never splits a UTF-8 character.

/// Splits `text` into pieces of at most `limit` characters.
pub fn chunk_markdown(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(16);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut open_fence: Option<String> = None;
    let mut rest = text;
    while !rest.is_empty() {
        let prefix = open_fence
            .as_ref()
            .map(|f| format!("{f}\n"))
            .unwrap_or_default();
        // Reserve room for a closing fence we may have to append.
        let reserve = prefix.chars().count() + 4;
        let budget = limit.saturating_sub(reserve).max(8);
        if prefix.chars().count() + rest.chars().count() <= limit {
            out.push(format!("{prefix}{rest}"));
            break;
        }
        let (cut, skip) = best_cut(rest, budget);
        let mut piece = format!("{prefix}{}", &rest[..cut]);
        open_fence = fence_open(&piece);
        if open_fence.is_some() {
            piece.push_str("\n```");
        }
        out.push(piece);
        rest = &rest[cut + skip..];
    }
    out
}

/// Returns where to cut and how many separator bytes to drop after the cut.
fn best_cut(s: &str, budget: usize) -> (usize, usize) {
    let hard = s.char_indices().nth(budget).map_or(s.len(), |(i, _)| i);
    let window = &s[..hard];
    for sep in ["\n\n", "\n", " "] {
        if let Some(i) = window.rfind(sep)
            && i > hard / 4
        {
            return (i, sep.len());
        }
    }
    (hard, 0)
}

/// Info string of the fence still open at the end of `piece` (which already carries any
/// reopened fence line), e.g. "```rust".
fn fence_open(piece: &str) -> Option<String> {
    let mut open: Option<String> = None;
    for line in piece.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            open = match open {
                Some(_) => None,
                None => Some(t.trim_end().to_string()),
            };
        }
    }
    open
}
