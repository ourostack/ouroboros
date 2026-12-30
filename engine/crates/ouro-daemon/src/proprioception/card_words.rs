//! Which desk cards a text names, by `track/slug`. The board and the note to the agent's other
//! copies both ask here, so a watch counts for the same card on every machine.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The agent's desks, read once for all the texts of a turn or a note.
pub(crate) struct CardDesks {
    roots: Vec<PathBuf>,
    /// What each folder has in it, so that many texts naming cards cost one look at each.
    listed: RefCell<HashMap<PathBuf, Rc<Vec<String>>>>,
}

impl CardDesks {
    pub(crate) fn read(bundle_root: &Path) -> Self {
        let roots = ouro_mind::bundle::desk_roots(bundle_root);
        let roots = roots.into_iter().map(|(_, root)| root).collect();
        Self {
            roots,
            listed: RefCell::default(),
        }
    }

    fn folders(&self, dir: &Path) -> Rc<Vec<String>> {
        let mut listed = self.listed.borrow_mut();
        let found = listed.entry(dir.to_path_buf());
        Rc::clone(found.or_insert_with(|| Rc::new(folders(dir))))
    }

    /// The cards that exist and that `text` names, whatever their state and archived or not.
    /// `read` is those this turn has read already.
    pub(crate) fn named<'a>(
        &self,
        text: &str,
        read: impl IntoIterator<Item = &'a String>,
    ) -> BTreeSet<String> {
        // An archived card's path has a folder that its id leaves out.
        let text = text.replace('\\', "/").to_lowercase();
        let text = text.replace("/_archive/", "/");
        let found_at = |id: &String| -> Vec<(Range<usize>, String)> {
            let all = places(&text, id).into_iter();
            all.map(|at| (at, id.clone())).collect()
        };
        let mut found: Vec<_> = read.into_iter().flat_map(found_at).collect();
        // Most text names no card, so only the tracks it mentions are listed.
        if text.contains('/') {
            for root in &self.roots {
                for desk in [root.join("_archive"), root.clone()] {
                    for track in self.folders(&desk).iter() {
                        if !text.contains(&format!("{}/", track.to_lowercase())) {
                            continue;
                        }
                        let track_dir = desk.join(track);
                        for dir in [track_dir.join("_archive"), track_dir] {
                            for slug in self.folders(&dir).iter() {
                                let id = format!("{track}/{slug}");
                                if found.iter().any(|(_, read)| *read == id) {
                                    continue;
                                }
                                let places = found_at(&id);
                                if !places.is_empty() && dir.join(slug).join("task.md").exists() {
                                    found.extend(places);
                                }
                            }
                        }
                    }
                }
            }
        }
        // `trips/京都駅` also has `trips/京都` in it, and names only the longer card.
        let within = |at: &Range<usize>, other: &Range<usize>| {
            other.len() > at.len() && other.start <= at.start && at.end <= other.end
        };
        let shorter = |at| found.iter().any(|(other, _)| within(at, other));
        let named = found.iter().filter(|(at, _)| !shorter(at));
        named.map(|(_, id)| id.clone()).collect()
    }
}

/// Where `text` has the card `id`, and not a longer word or a file such as `boat.sh`.
/// Any folder may come before it, as another machine can keep the desk anywhere.
fn places(text: &str, id: &str) -> Vec<Range<usize>> {
    let id = id.to_lowercase();
    let all = text.match_indices(&id).map(|(at, _)| at..at + id.len());
    all.filter(|at| {
        let (before, after) = (&text[..at.start], &text[at.end..]);
        let file = after
            .strip_prefix('.')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric()));
        !file && !before.ends_with(joins) && !after.starts_with(joins)
    })
    .collect()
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
            "desk/trips/京都",
            "desk/trips/京都駅",
            "desk/旅/船",
            "desk/船旅/船",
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
            ("看trips/京都駅的记录", &["trips/京都駅"]),
            (
                "trips/京都 and trips/京都駅",
                &["trips/京都", "trips/京都駅"],
            ),
            ("船旅/船", &["船旅/船"]),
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
            let found: Vec<_> = desks.named(text, []).into_iter().collect();
            assert_eq!(found, cards, "{text}");
        }
        // Every folder was listed once, and a card already read needs no second look.
        fs::remove_dir_all(root.join("desk")).unwrap();
        assert!(desks.named("trips/boat", []).is_empty());
        let read = ["trips/boat".to_string()];
        assert_eq!(desks.named("trips/boat", &read), read.into());
        fs::create_dir_all(root.join("desk/trips/new")).unwrap();
        fs::write(root.join("desk/trips/new/task.md"), "").unwrap();
        assert!(desks.named("trips/new", []).is_empty());
    }
}
