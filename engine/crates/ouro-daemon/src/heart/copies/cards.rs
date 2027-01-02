//! Cards that changed on one copy lately, for the others. What people ask for is kept on cards, and
//! the bundle's sync brings those over only every quarter of an hour: a copy that stops before
//! then would take a fresh ask with it. They travel with the words of the chats, encrypted alike,
//! and only a turn that nobody but Family reads is shown them.
//!
//! Only the agent's own desk: the bundle's sync doesn't carry the others.

use super::*;
use crate::heart::cards::card_field;
use std::collections::BTreeSet;
use std::time::SystemTime;

/// How long a changed card is told of. Sync can be held up for hours by a conflict.
const CHANGED: Duration = Duration::from_secs(24 * 60 * 60);
/// What one card may take. A longer one is told by its next step and its newest rows.
// 4 KiB: Ouroboros 2027-01-01, #6332, a new card is 1 to 3 KiB; guess, not measured
const CARD_BYTES: usize = 4 * 1024;
/// What all of them may take in a note, and in a turn. The rest are named.
// 32 KiB: Ouroboros 2027-01-01, #6332, half of what the chats get; guess, not measured
const CARDS_BYTES: usize = 32 * 1024;
/// How long a turn, a tool or the last note waits for git to say which version a card is, or whether
/// that was ever here.
// 5 s: Ouroboros 2027-01-01, #6332, as long as a chat waits for the notes; guess, not measured
pub(super) const LOOK_LIMIT: Duration = Duration::from_secs(5);

/// A card as it was on the copy that tells of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Told {
    id: String,
    /// Git's id for this version of its `task.md`.
    version: String,
    at_ms: u64,
    /// `None` when there was no room: then only its name is told.
    text: Option<String>,
}

/// How long a card's file has to be unchanged before git's id for it is kept: some disks keep times
/// so roughly that a file can change again without showing it.
// 2 s: Claude 2027-01-01, #6436; the roughest file times in use (FAT)
const SETTLED: Duration = Duration::from_secs(2);

/// A card's file, when it last changed and how long it is.
pub(super) type Seen = (PathBuf, SystemTime, u64);

/// The live cards on the agent's own desk that changed within [`CHANGED`], newest first.
fn changed(bundle: &Path) -> Vec<Seen> {
    let folders = |dir: &Path| -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|e| e.path()).collect()
    };
    let files = folders(&bundle.join("desk"))
        .into_iter()
        .flat_map(|track| folders(&track))
        .map(|card| card.join("task.md"));
    let now = SystemTime::now();
    let mut found: Vec<_> = files
        .filter_map(|file| {
            let meta = std::fs::metadata(&file).ok()?;
            let at = meta.modified().ok()?;
            // A time ahead of the clock is a change too.
            let old = now.duration_since(at).is_ok_and(|ago| ago >= CHANGED);
            (!old).then_some((file, at, meta.len()))
        })
        .collect();
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found
}

fn id_of(file: &Path) -> Option<String> {
    let card = file.parent()?;
    let name = |p: &Path| Some(p.file_name()?.to_string_lossy().into_owned());
    Some(format!("{}/{}", name(card.parent()?)?, name(card)?))
}

/// The start of `text` that fits `room`, and whether that is all of it.
fn fit(text: &str, room: usize) -> (&str, bool) {
    let mut end = room.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], end == text.len())
}

/// What a turn needs of a card: all of a short one, or what is asked and comes next of a long one.
fn gist(card: &str) -> String {
    if card.len() <= CARD_BYTES {
        return card.to_string();
    }
    let mut gist = String::new();
    for name in ["title", "status"] {
        gist.push_str(&format!("{name}: {}\n", card_field(card, name)));
    }
    let next = card.split_once("**Next step:**").map(|(_, rest)| rest);
    let next = next.and_then(|rest| rest.split("\n\n").next());
    let (next, whole) = fit(next.unwrap_or_default().trim(), CARD_BYTES / 2);
    gist.push_str(&format!("next step: {next}"));
    if !whole {
        gist.push_str(" [cut]");
    }
    // A new ask is a new row, and those come last.
    let rows = card.split_once("\n## Steps").map(|(_, rest)| rest);
    let rows = rows.and_then(|rest| rest.split("\n## ").next());
    let rows: Vec<_> = (rows.unwrap_or_default().lines())
        .filter(|l| l.starts_with('|'))
        .collect();
    let mut room = CARD_BYTES.saturating_sub(gist.len());
    let fits = rows.iter().rev().take_while(|row| {
        let fits = row.len() < room;
        room = room.saturating_sub(row.len() + 1);
        fits
    });
    let fits = fits.count();
    for row in &rows[rows.len() - fits..] {
        gist.push_str(&format!("\n{row}"));
    }
    gist.push_str("\n[only part of this card is shown]");
    gist
}

impl Copies {
    /// Whether a card changed since the last note that told of them.
    pub(crate) fn cards_news(&self) -> bool {
        self.cards_seen() != lock(&self.state).told_cards
    }

    pub(super) fn cards_seen(&self) -> Vec<Seen> {
        changed(&self.place.bundle)
    }

    /// Whether a card changed that the words kept as `conversation` don't tell of.
    pub(super) fn cards_untold(&self, conversation: Option<&str>) -> bool {
        let seen = self.cards_seen();
        let files: Vec<_> = seen.iter().map(|(file, ..)| file.as_path()).collect();
        let told = conversation.filter(|id| !id.is_empty()).and_then(|id| {
            let sealed = self.words_at(id)?;
            unseal::<conversation::Snapshot>(&sealed, &key(&self.place.bundle)?)
        });
        let versions = self.versions(&files, Instant::now() + LOOK_LIMIT);
        versions.is_none_or(|versions| {
            let told = told.as_ref().map_or(&[][..], |words| words.cards().0);
            !(versions.iter()).all(|version| told.iter().any(|card| card.version == *version))
        })
    }

    /// The cards to tell of and git's id for what each has now, or no ids when git couldn't say
    /// within `limit`. It is asked only for those that changed since it last said.
    pub(super) fn look_at_cards(&self, limit: Duration) -> (Vec<Seen>, Option<Vec<String>>) {
        let seen = self.cards_seen();
        let mut known = lock(&self.state).card_versions.clone();
        known.retain(|card, _| seen.contains(card));
        let new: Vec<_> = seen.iter().filter(|c| !known.contains_key(*c)).collect();
        let files: Vec<_> = new.iter().map(|(file, ..)| file.as_path()).collect();
        let now = SystemTime::now();
        let Some(ids) = self.versions(&files, Instant::now() + limit) else {
            return (seen, None);
        };
        known.extend(new.into_iter().cloned().zip(ids));
        let versions = seen.iter().filter_map(|card| known.get(card).cloned());
        let versions = versions.collect();
        known.retain(|(_, at, _), _| now.duration_since(*at).is_ok_and(|ago| ago >= SETTLED));
        lock(&self.state).card_versions = known;
        (seen, Some(versions))
    }

    /// What this copy's note tells of its cards, as [`Self::look_at_cards`] found them.
    pub(super) fn cards_to_tell(
        &self,
        daemon: &Daemon,
        (seen, versions): &(Vec<Seen>, Option<Vec<String>>),
    ) -> Option<Vec<Told>> {
        let versions = versions.as_ref()?;
        let redactor = daemon.redactor();
        let mut room = CARDS_BYTES;
        let told = seen
            .iter()
            .zip(versions)
            .filter_map(|((file, at, _), version)| {
                let text = std::fs::read(file).ok()?;
                let text = String::from_utf8_lossy(&text);
                let text = gist(&redactor.redact(&text));
                let fits = text.len() <= room;
                if fits {
                    room -= text.len();
                }
                Some(Told {
                    id: id_of(file)?,
                    version: version.clone(),
                    at_ms: (at.duration_since(SystemTime::UNIX_EPOCH))
                        .map_or(0, |at| at.as_millis() as u64),
                    text: fits.then_some(text),
                })
            });
        Some(told.collect())
    }

    /// Git's id for what each of `files` has now.
    fn versions(&self, files: &[&Path], until: Instant) -> Option<Vec<String>> {
        if files.is_empty() {
            return Some(Vec::new());
        }
        let mut git = git_in(&self.place.bundle);
        git.args(["hash-object", "--stdin-paths"]);
        let paths: String = files.iter().map(|f| format!("{}\n", f.display())).collect();
        let left = until.saturating_duration_since(Instant::now());
        let out = run_until(git, Some(&paths), left, &self.stop).ok()?;
        let ids: Vec<_> = out.lines().map(str::to_string).collect();
        (ids.len() == files.len()).then_some(ids)
    }

    /// Takes out of `told` the versions that this copy's desk has, or once had: one changed here
    /// since, moved or finished is still in the history. `false` when git couldn't say.
    fn leave_out_known(
        &self,
        told: &mut Vec<(Told, bool)>,
        uncertain: &mut BTreeSet<String>,
    ) -> bool {
        let until = Instant::now() + LOOK_LIMIT;
        let path = |card: &Told| format!("desk/{}/task.md", card.id);
        let paths = |card: &Told| {
            let (track, slug) = card.id.split_once('/').unwrap_or_default();
            let desk = self.place.bundle.join("desk");
            [
                desk.join(track).join(slug).join("task.md"),
                desk.join(track).join("_archive").join(slug).join("task.md"),
                desk.join("_archive").join(track).join(slug).join("task.md"),
                desk.join("_archive")
                    .join(track)
                    .join("_archive")
                    .join(slug)
                    .join("task.md"),
            ]
        };
        let files: HashSet<_> = told.iter().flat_map(|(card, _)| paths(card)).collect();
        let files: Vec<_> = (files.iter())
            .filter(|file| file.is_file())
            .cloned()
            .collect();
        let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
        let Some(here) = self.versions(&files, until) else {
            return false;
        };
        told.retain(|(card, _)| !here.contains(&card.version));
        if told.is_empty() {
            return true;
        }
        let mut git = git_in(&self.place.bundle);
        // `--branches`, so that a bundle with no commit yet has an empty history and not an error.
        git.args(["log", "--format=", "--raw", "--no-abbrev", "-m"])
            .args(["--full-history", "--branches", "--"])
            .args(told.iter().map(|(card, _)| path(card)));
        let left = until.saturating_duration_since(Instant::now());
        let Ok(log) = run_until(git, None, left, &self.stop) else {
            return false;
        };
        told.retain(|(card, _)| !log.contains(&card.version));
        // An uncommitted version may never have entered the history. A different file here
        // proves neither that the reported version is new nor that this one is newer.
        told.retain(|(card, _)| {
            if paths(card).iter().any(|file| file.exists()) {
                uncertain.insert(card.id.clone());
                false
            } else {
                true
            }
        });
        true
    }

    /// The cards that changed on another copy and aren't here yet, and whether there may be more.
    /// Only for a turn that nobody but Family reads. It goes by the notes as last read; `missed`
    /// says that the newest couldn't be.
    pub(crate) fn cards_elsewhere(&self, missed: bool) -> Option<String> {
        let now = self.clock.now_ms();
        let (mut gap, mut told) = {
            let state = lock(&self.state);
            // An agent with no other copy misses nothing when the remote is out of reach.
            let mut gap = missed
                || !state.unread.is_empty()
                || state.heard_within(now, FORGOTTEN)
                    && (state.blind_since.is_some() || state.cant_tell(now).is_some());
            let mut told: Vec<(Told, bool)> = Vec::new();
            let peers = state.peers.values();
            for peer in peers.filter(|p| now.saturating_sub(p.moved_ms) < FORGOTTEN) {
                // One that went quiet may have changed a card after its last note. One that has
                // slept for longer isn't worth a warning at every message.
                let lately = u128::from(now.saturating_sub(peer.moved_ms)) < CHANGED.as_millis();
                let quiet = !peer.alive(now) && !peer.note.stopped;
                gap |= lately && (quiet || peer.note.cards_untold);
                let Some(words) = &peer.note.words else {
                    // A build from before notes told of chats tells of no cards either. Saying so
                    // at every message, for as long as it runs, would help nobody.
                    gap |= peer.note.conversation.is_some();
                    continue;
                };
                let (cards, unread) = words.cards();
                gap |= unread;
                told.extend(cards.iter().map(|card| (card.clone(), peer.alive(now))));
            }
            (gap, told)
        };
        told.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id).then_with(|| a.version.cmp(&b.version)));
        let mut seen = HashSet::new();
        told.retain(|(card, _)| {
            let plain = |part: &str| {
                !part.is_empty() && !part.starts_with('.') && !part.contains(['/', '\\', ':'])
            };
            let path = card.id.split_once('/');
            path.is_some_and(|(track, slug)| {
                plain(track) && plain(slug) && !slug.contains(['/', '\\'])
            }) && seen.insert((card.id.clone(), card.version.clone()))
        });
        let mut uncertain = BTreeSet::new();
        if !told.is_empty() && !self.leave_out_known(&mut told, &mut uncertain) {
            // They may be old ones, so they aren't news.
            told.clear();
            gap = true;
        }
        let mut versions = HashMap::new();
        for (card, _) in &told {
            if versions.insert(&card.id, &card.version).is_some() {
                uncertain.insert(card.id.clone());
            }
        }
        told.retain(|(card, _)| !uncertain.contains(&card.id));
        let mut lines = Vec::new();
        let (mut room, mut named) = (CARDS_BYTES, Vec::new());
        for (card, _) in &told {
            match card.text.as_ref().filter(|text| text.len() <= room) {
                Some(text) => {
                    room -= text.len();
                    let at = format_iso8601_utc(card.at_ms);
                    lines.push(format!(
                        "- {}, reported file time {at}: {}",
                        card.id,
                        json!(text)
                    ));
                }
                None => named.push(card.id.as_str()),
            }
        }
        if !named.is_empty() {
            lines.push(format!(
                "- also changed, not shown here: {}",
                named.join(", ")
            ));
        }
        if !lines.is_empty() {
            lines.insert(0, "Cards of yours reported by another copy and not known on this desk yet (quoted, ordered by id; file times do not establish which version is newer). They are your own work and promises. When someone asks what is open, count those that are, by their status, and don't make the same card again:".into());
        }
        if !uncertain.is_empty() {
            gap = true;
            lines.push(format!(
                "Differing versions of these cards were not shown because their order is unknown: {}.",
                uncertain.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        // While its copy is up, a card told of by name only comes with the next sync.
        gap |= told
            .iter()
            .any(|(card, alive)| card.text.is_none() && !alive);
        if gap {
            lines.push("Your desk here may be missing cards that changed lately on another copy. If someone asks about something you can't find on it, say that it may not have reached you yet instead of saying there is nothing.".into());
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_long_card_keeps_its_next_step_and_its_newest_rows() {
        let rows: String = (0..200)
            .map(|n| format!("| step-{n} | — | — | pending | asked {n} |\n"))
            .collect();
        let card = format!(
            "---\ntitle: The boat\nstatus: processing\n---\n\n**Next step:** Paint it.\n\n## Steps\n\n{rows}\n## Log\n\n| not a step |\n"
        );
        let gist = gist(&card);
        assert!(gist.len() <= CARD_BYTES + 64, "{}", gist.len());
        for told in [
            "The boat",
            "processing",
            "Paint it.",
            "asked 199",
            "only part",
        ] {
            assert!(gist.contains(told), "{told}: {gist}");
        }
        assert!(!gist.contains("asked 0 ") && !gist.contains("not a step"));
        let short = "---\ntitle: x\n---\nall of it";
        assert_eq!(super::gist(short), short);
        // Cut between characters.
        assert_eq!(fit("aé", 2), ("a", false));
    }
}
