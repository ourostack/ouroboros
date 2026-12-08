//! Canonical reaction names mapped to the emoji each platform understands.

const TABLE: &[(&str, &str, &[&str])] = &[
    ("thumbs_up", "👍", &["+1", "like"]),
    ("thumbs_down", "👎", &["-1", "dislike"]),
    ("check", "✅", &["white_check_mark", "done"]),
    ("eyes", "👀", &["looking"]),
    ("heart", "❤️", &["love"]),
    ("laugh", "😂", &["joy"]),
    ("warning", "⚠️", &[]),
    ("hourglass", "⏳", &["working"]),
];

/// Emoji for a canonical name or alias; `None` when the platform has no equivalent.
pub fn to_emoji(name: &str) -> Option<&'static str> {
    let n = name.trim().trim_matches(':').to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(canon, _, aliases)| *canon == n || aliases.contains(&n.as_str()))
        .map(|(_, emoji, _)| *emoji)
}

/// Canonical name for an emoji or a platform alias (Teams uses names like `like`).
pub fn from_platform(raw: &str) -> Option<&'static str> {
    let n = raw.trim().trim_matches(':').to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(canon, emoji, aliases)| {
            *canon == n || *emoji == raw.trim() || aliases.contains(&n.as_str())
        })
        .map(|(canon, _, _)| *canon)
}
