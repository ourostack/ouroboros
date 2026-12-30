//! Which desk cards a text names, by `track/slug`. The board and the note to the agent's other
//! copies both ask here, so a watch counts for the same card on every machine.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The agent's desks, read once for all the texts of a turn or a note.
pub(crate) struct CardDesks {
    roots: Vec<PathBuf>,
}

/// A text, in the form its cards are looked for in.
pub(crate) struct CardWords<'a> {
    desks: &'a CardDesks,
    text: String,
}

impl CardDesks {
    pub(crate) fn read(bundle_root: &Path) -> Self {
        let roots = ouro_mind::bundle::desk_roots(bundle_root);
        let roots = roots.into_iter().map(|(_, root)| root).collect();
        Self { roots }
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
    /// Whether the text names the card `id`, not a longer name or a file such as `boat.sh`.
    pub(crate) fn name(&self, id: &str) -> bool {
        let id = id.to_lowercase();
        self.text.match_indices(&id).any(|(at, _)| {
            let (before, after) = (&self.text[..at], &self.text[at + id.len()..]);
            let file = after
                .strip_prefix('.')
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric()));
            !file && !before.ends_with(joins) && !after.starts_with(joins)
        })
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

/// Whether `c`, beside a name, makes it a longer one. Text in Thai, Lao, Burmese, Khmer, Chinese,
/// Japanese or Korean can touch a name with no space between.
fn joins(c: char) -> bool {
    let touches = matches!(
        c,
        '\u{e00}'..='\u{eff}' | '\u{1000}'..='\u{109f}' | '\u{1780}'..='\u{17ff}' | '\u{2e80}'..
    );
    let accent = ('\u{300}'..='\u{36f}').contains(&c);
    "-_".contains(c) || accent || (c.is_alphanumeric() && !touches)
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
        let config = json!({"desks": {"team": root.join("Team Notes")}});
        fs::write(root.join("agent.json"), config.to_string()).unwrap();
        for card in [
            "desk/trips/boat",
            "desk/trips/boat-hire",
            "desk/trips/v2",
            "desk/trips/v2.1",
            "desk/trips/café",
            "desk/trips/bi",
            "desk/trips/biển",
            "desk/trips/船",
            "desk/trips/_archive/ferry",
            "desk/_archive/old/train",
            "desk/_archive/old/_archive/tram",
            "Team Notes/home/garden",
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
            (
                "cat \"${DESK:-$HOME/desk}/trips/boat/log.md\"",
                &["trips/boat"],
            ),
            (
                r#"bash -c "cat \"$DESK\"/trips/boat/log.md""#,
                &["trips/boat"],
            ),
            ("cat $DESK//trips/boat/log.md", &["trips/boat"]),
            (
                "https://github.com/me/desk/blob/main/trips/boat/task.md",
                &["trips/boat"],
            ),
            ("Watch …trips/boat… then tell Sam", &["trips/boat"]),
            ("trips/boat...", &["trips/boat"]),
            ("读trips/boat的记录", &["trips/boat"]),
            ("看trips/船的记录", &["trips/船"]),
            ("trips/biển", &["trips/biển"]),
            ("trips/bi", &["trips/bi"]),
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
            (
                "cat '/Users/me/Team Notes/home/garden/task.md'",
                &["home/garden"],
            ),
            ("home/garden or trips/boat", &["home/garden", "trips/boat"]),
            ("trips/photos, trips/boats, daytrips/boat", &[]),
            ("sh /work/trips/boat.sh; cat docs/trips/boat.md", &[]),
            ("cat trips/boat.md", &[]),
            ("ls src/main.rs /tmp", &[]),
            ("Call Sam about the boat", &[]),
        ] {
            let found: Vec<_> = desks.words(text).cards().into_iter().collect();
            assert_eq!(found, cards, "{text}");
        }
    }
}
