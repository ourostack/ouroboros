//! Which desk cards a text names, by `track/slug`. The board and the note to the agent's other
//! copies both ask here, so a watch counts for the same card on every machine.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The agent's desks, read once for all the texts of a turn or a note.
pub(crate) struct CardDesks {
    roots: Vec<PathBuf>,
    /// What can come before `track/slug` in a path to a card.
    folders: Vec<String>,
}

/// A text, in the form its cards are looked for in.
pub(crate) struct CardWords<'a> {
    desks: &'a CardDesks,
    text: String,
}

impl CardDesks {
    pub(crate) fn read(bundle_root: &Path) -> Self {
        let mut roots = Vec::new();
        let mut folders = [".", "..", "_archive", "desk"].map(String::from).to_vec();
        for (name, root) in ouro_mind::bundle::desk_roots(bundle_root) {
            let folder = root.file_name().map(|f| f.to_string_lossy().into_owned());
            folders.extend(
                [name, folder]
                    .into_iter()
                    .flatten()
                    .map(|f| f.to_lowercase()),
            );
            roots.push(root);
        }
        Self { roots, folders }
    }

    pub(crate) fn words(&self, text: &str) -> CardWords<'_> {
        // An archived card's path has a folder that its id leaves out.
        let text = text.replace('\\', "/").to_lowercase();
        CardWords {
            desks: self,
            text: text.replace("/_archive/", "/"),
        }
    }
}

impl CardWords<'_> {
    /// Whether the text names the card `id`, not a longer name or another folder's file.
    pub(crate) fn name(&self, id: &str) -> bool {
        let id = id.to_lowercase();
        let (Some(first), Some(last)) = (id.chars().next(), id.chars().next_back()) else {
            return false;
        };
        self.text.match_indices(&id).any(|(at, _)| {
            let (before, after) = (&self.text[..at], &self.text[at + id.len()..]);
            let starts = match before.strip_suffix('/') {
                Some(path) => self.on_a_desk(path),
                None => !before.ends_with(|c| joins(first, c)),
            };
            let longer = after
                .strip_prefix('.')
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric()));
            starts && !longer && !after.starts_with(|c| joins(last, c))
        })
    }

    /// Whether the folder `path` ends in can be a desk. A shell variable may hold one.
    fn on_a_desk(&self, path: &str) -> bool {
        let path = path.trim_end_matches(['"', '\'']);
        let folder = path
            .rsplit(|c: char| c.is_whitespace() || "/\"'`()[]<>=,;:".contains(c))
            .next()
            .unwrap_or_default();
        folder.contains(['$', '%']) || self.desks.folders.iter().any(|f| f == folder)
    }

    /// The cards that exist and that the text names, whatever their state and archived or not.
    /// Only the tracks it mentions are listed, since most text names no card.
    pub(crate) fn cards(&self) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        if !self.text.contains('/') {
            return found;
        }
        for root in &self.desks.roots {
            for desk in [root.join("_archive"), root.clone()] {
                for track in folders(&desk) {
                    if !self.text.contains(&format!("{}/", track.to_lowercase())) {
                        continue;
                    }
                    let track_dir = desk.join(&track);
                    for dir in [track_dir.join("_archive"), track_dir] {
                        for slug in folders(&dir) {
                            let id = format!("{track}/{slug}");
                            if self.name(&id) && dir.join(slug).join("task.md").exists() {
                                found.insert(id);
                            }
                        }
                    }
                }
            }
        }
        found
    }
}

/// Whether `c`, beside a name's outermost character `edge`, makes it a longer name. Chinese,
/// Japanese, Korean and Thai put no space around one. A cut text ends in `…`.
fn joins(edge: char, c: char) -> bool {
    const UNSPACED: char = '\u{e00}';
    matches!(c, '-' | '_' | '…') || (c.is_alphanumeric() && (c < UNSPACED || edge >= UNSPACED))
}

fn folders(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with(['_', '.']))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::CardDesks;
    use serde_json::json;
    use std::fs;

    #[test]
    fn text_names_each_card_that_exists_however_it_is_spelled_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = json!({"desks": {"team": root.join("shared")}});
        fs::write(root.join("agent.json"), config.to_string()).unwrap();
        for card in [
            "desk/trips/boat",
            "desk/trips/boat-hire",
            "desk/trips/v2",
            "desk/trips/v2.1",
            "desk/trips/café",
            "desk/trips/_archive/ferry",
            "desk/_archive/old/train",
            "desk/_archive/old/_archive/tram",
            "shared/home/garden",
        ] {
            fs::create_dir_all(root.join(card)).unwrap();
            fs::write(root.join(card).join("task.md"), "").unwrap();
        }
        fs::create_dir_all(root.join("desk/trips/photos")).unwrap();
        let desks = CardDesks::read(root);
        for (text, cards) in [
            ("Call Sam about trips/boat.", &["trips/boat"][..]),
            ("Read desk/trips/boat/task.md", &["trips/boat"]),
            (r"type C:\me\desk\trips\boat\task.md", &["trips/boat"]),
            ("cat \"$DESK\"/trips/boat/task.md", &["trips/boat"]),
            ("cat ${DESK}/trips/boat/log.md", &["trips/boat"]),
            ("读trips/boat的记录", &["trips/boat"]),
            ("Trips/Boat", &["trips/boat"]),
            ("`trips/boat-hire`", &["trips/boat-hire"]),
            ("(trips/v2.1)", &["trips/v2.1"]),
            ("trips/v2, then", &["trips/v2"]),
            ("trips/café, then rest", &["trips/café"]),
            ("trips/ferry", &["trips/ferry"]),
            ("cat desk/trips/_archive/ferry/task.md", &["trips/ferry"]),
            ("cat desk/trips/_archive/boat/task.md", &["trips/boat"]),
            ("old/train and old/tram", &["old/train", "old/tram"]),
            ("team/home/garden", &["home/garden"]),
            ("~/shared/home/garden/task.md", &["home/garden"]),
            ("home/garden or trips/boat", &["home/garden", "trips/boat"]),
            ("trips/photos, trips/boats, daytrips/boat", &[]),
            ("sh /work/trips/boat.sh; cat docs/trips/boat.md", &[]),
            ("cd /work/trips/boat", &[]),
            ("cat trips/boat.md", &[]),
            ("Look at trips/caf…", &[]),
            ("ls src/main.rs /tmp", &[]),
            ("Call Sam about the boat", &[]),
        ] {
            let found: Vec<_> = desks.words(text).cards().into_iter().collect();
            assert_eq!(found, cards, "{text}");
        }
    }
}
