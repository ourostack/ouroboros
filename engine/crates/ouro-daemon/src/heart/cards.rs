//! Reads the desk's cards by id (`track/slug`), on any of the agent's desks, archived or not.

use std::path::{Path, PathBuf};

pub(crate) struct CardStep {
    pub name: String,
    pub depends_on: Vec<String>,
    pub state: String,
    pub evidence: String,
}

impl CardStep {
    pub(super) fn settled(&self) -> bool {
        matches!(&*self.state, "delivered" | "dropped")
    }

    pub(super) fn tells(&self) -> bool {
        let more = self.name.strip_prefix(super::asks_to_cards::TELL);
        more.is_some_and(|more| {
            more.is_empty()
                || more
                    .strip_prefix('-')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
        })
    }
}

fn cells(row: &str) -> Option<Vec<String>> {
    let row = row.trim();
    if !row.contains('|') {
        return None;
    }
    let row = row.strip_prefix('|').unwrap_or(row).replace("\\|", "\0");
    let row = row.strip_suffix('|').unwrap_or(&row);
    let cells = row.split('|').map(|c| c.trim().replace('\0', "|"));
    Some(cells.collect())
}

/// The rows of the card's `## Steps` table. None when one can't be read, as it may be open work.
pub(crate) fn steps(card: &str) -> Option<Vec<CardStep>> {
    use pulldown_cmark::{Event, HeadingLevel, Parser, Tag};
    let heading = Parser::new(card)
        .into_offset_iter()
        .find_map(|(event, at)| {
            let steps = matches!(
                event,
                Event::Start(Tag::Heading {
                    level: HeadingLevel::H2,
                    ..
                })
            ) && card[at.clone()].trim().eq_ignore_ascii_case("## Steps");
            steps.then_some(at)
        })?;
    let mut lines = card[heading.end..]
        .lines()
        .skip_while(|l| l.trim().is_empty());
    let heading = cells(lines.next()?)?;
    let column = |name: &str| heading.iter().position(|c| c.eq_ignore_ascii_case(name));
    let (name, depends_on) = (column("step")?, column("depends on")?);
    let (state, evidence) = (column("state")?, column("evidence")?);
    let separator = cells(lines.next()?)?;
    if separator.len() != heading.len()
        || separator.iter().any(|cell| {
            let dashes = cell.trim_matches(':');
            dashes.is_empty() || !dashes.chars().all(|c| c == '-')
        })
    {
        return None;
    }
    let plain = |s: &str| s.trim().trim_matches('`').to_string();
    let mut names = std::collections::HashSet::new();
    lines
        .take_while(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
        .map(|line| {
            let row = cells(line)?;
            (row.len() == heading.len()
                && !plain(&row[name]).is_empty()
                && !row[state].is_empty()
                && names.insert(plain(&row[name])))
            .then(|| CardStep {
                name: plain(&row[name]),
                depends_on: row[depends_on].split(',').map(plain).collect(),
                state: row[state].to_lowercase(),
                evidence: row[evidence].clone(),
            })
        })
        .collect()
}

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
    find_card(bundle_root, id).is_some_and(|card| card_field(&card.text, "status") != "cancelled")
}

/// A card as it was read, and where.
pub(crate) struct Card {
    pub desk: PathBuf,
    pub file: PathBuf,
    pub text: String,
    pub archived: bool,
}

/// First readable live card across all desks, then the archives in the same order.
pub(crate) fn find_card(bundle_root: &Path, id: &str) -> Option<Card> {
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    let (track, slug) = id.split_once('/').filter(|(t, s)| plain(t) && plain(s))?;
    let desks = ouro_mind::bundle::desk_roots(bundle_root);
    let live = desks
        .iter()
        .map(|(_, desk)| (desk, desk.join(track).join(slug), false));
    let archived = desks.iter().flat_map(|(_, desk)| {
        let archived_track = desk.join("_archive").join(track);
        [
            (desk, desk.join(track).join("_archive").join(slug), true),
            (desk, archived_track.join(slug), true),
            (desk, archived_track.join("_archive").join(slug), true),
        ]
    });
    live.chain(archived).find_map(|(desk, dir, archived)| {
        let file = dir.join("task.md");
        let text = std::fs::read_to_string(&file).ok()?;
        Some(Card {
            desk: desk.clone(),
            file,
            text,
            archived,
        })
    })
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

/// The file of every card on `desk` that isn't archived.
pub(crate) fn live_card_files(desk: &Path) -> Vec<PathBuf> {
    let live = |dir: &PathBuf| {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        !name.starts_with(['_', '.'])
    };
    let tracks = folders(desk).into_iter().filter(live);
    let cards = tracks.flat_map(|track| folders(&track)).filter(live);
    let files = cards.map(|dir| dir.join("task.md"));
    files.filter(|file| file.is_file()).collect()
}

/// Every card's file on `desk`, archived or not.
pub(crate) fn card_files(desk: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in [desk.to_path_buf(), desk.join("_archive")] {
        for track in folders(&root) {
            for cards in [track.join("_archive"), track] {
                let found = folders(&cards).into_iter().map(|dir| dir.join("task.md"));
                files.extend(found.filter(|file| file.is_file()));
            }
        }
    }
    files
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_live_card_on_any_desk_is_read_before_an_archived_one() {
        let bundle = tempfile::tempdir().unwrap();
        let nora = tempfile::tempdir().unwrap();
        let desks = serde_json::json!({"desks": {"nora": nora.path()}}).to_string();
        std::fs::write(bundle.path().join("agent.json"), desks).unwrap();
        let put = |dir: std::path::PathBuf, status: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("task.md"), format!("---\nstatus: {status}\n---\n")).unwrap();
        };
        put(bundle.path().join("desk/_archive/trips/boat"), "cancelled");
        assert!(!is_card(bundle.path(), "trips/boat"));
        put(nora.path().join("trips/boat"), "processing");
        assert!(is_card(bundle.path(), "trips/boat"));
    }
}
