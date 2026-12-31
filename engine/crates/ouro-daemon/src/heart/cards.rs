//! Reads the desk's cards by id (`track/slug`), on any of the agent's desks, archived or not.

use std::path::Path;

/// What a desk card's frontmatter gives for `name`, or nothing.
pub(crate) fn card_field(card: &str, name: &str) -> String {
    let lines = card.lines().skip(1).take_while(|l| l.trim_end() != "---");
    let value = lines
        .filter_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .next()
        .unwrap_or_default();
    value.trim().trim_matches(['\'', '"']).to_string()
}

/// Whether `id` is a card on one of the desks that was not cancelled.
pub(crate) fn is_card(bundle_root: &Path, id: &str) -> bool {
    read_card(bundle_root, id).is_some_and(|card| card_field(&card, "status") != "cancelled")
}

/// First readable live card across all desks, then the archives in the same order.
fn read_card(bundle_root: &Path, id: &str) -> Option<String> {
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    let (track, slug) = id.split_once('/').filter(|(t, s)| plain(t) && plain(s))?;
    let desks = ouro_mind::bundle::desk_roots(bundle_root);
    let live = desks.iter().map(|(_, desk)| desk.join(track).join(slug));
    let archived = desks.iter().flat_map(|(_, desk)| {
        let archived_track = desk.join("_archive").join(track);
        [
            desk.join(track).join("_archive").join(slug),
            archived_track.join(slug),
            archived_track.join("_archive").join(slug),
        ]
    });
    live.chain(archived)
        .find_map(|dir| std::fs::read_to_string(dir.join("task.md")).ok())
}
