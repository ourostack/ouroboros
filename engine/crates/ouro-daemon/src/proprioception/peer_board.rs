//! Agents of one Family see each other's boards: the cards each is working on, as it left them.
//!
//! A board travels with the messages the agents already send each other, signed and sealed with the
//! text, so nothing polls and no machine has to answer for the other to look. [`publish`] leaves
//! the board where the A2A sense finds it; the peer's daemon reads the newest one back from its
//! own journal with [`boards`]. What is on it is information: nobody waits for it, and only its
//! owner writes it. It says what a card says, and the limits people set, never what else someone
//! said in a chat, and nothing about what its owner lists under `senses.a2a.keepOffBoard`.

use super::lessons;
use super::limits::{self, Limit};
use super::now_board::View;
use super::related::{Page, cards_in, plain};
use ouro_core::Trust;
use ouro_core::redact::SecretRedactor;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::UNIX_EPOCH;

/// The most a board takes in a message. Chosen by this lane's agent on 2026-12-22: half of what a
/// peer accepts in one request (`MAX_A2A_REQUEST_BYTES`, 128 KiB), so that with sealing and the
/// text it still arrives. Sure of the need, less of the exact size. The cards touched longest ago
/// are left off first.
const BOARD_BYTES: usize = 64 * 1024;
/// How many of a person's lines go with a card, newest first, as many as a lookup shows.
const SAID: usize = super::related::RULINGS;

/// One card as its owner left it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Row {
    /// `track/slug`.
    pub id: String,
    pub title: String,
    pub status: String,
    pub next: String,
    /// Its steps that are blocked or in review: what is about to be settled.
    pub waiting: Vec<String>,
    /// What people whom both agents serve said on the card.
    pub said: Vec<String>,
}

/// What one peer was working on when it last sent its board.
pub(crate) struct Board {
    pub who: String,
    pub friend_id: String,
    pub at_ms: u64,
    /// When its last message came, with a board or without.
    pub heard_ms: u64,
    pub rows: Vec<Row>,
    /// The people it serves, as [`marks`] has them.
    pub serves: Vec<String>,
    /// The lessons it keeps, so that one learned twice shows.
    pub lessons: Vec<String>,
    /// The limits people set with it.
    pub rulings: Vec<Limit>,
}

/// What was last left for the peers, so that only a change is written again.
#[derive(Default)]
pub(crate) struct Left {
    from: String,
    /// The people each peer serves, by the peer's friend id, as its last board said.
    serves: BTreeMap<String, Vec<String>>,
}

/// Whether this record is another agent's. An older record has no `kind`; a DID is an agent's.
pub(super) fn is_agent(friend: &FriendRecord) -> bool {
    match friend.kind.as_deref() {
        Some(kind) => kind == "agent",
        None => dids(friend).next().is_some(),
    }
}

fn dids(friend: &FriendRecord) -> impl Iterator<Item = &str> {
    let ids = friend.external_ids.iter().map(|e| e.external_id.as_str());
    ids.filter(|id| id.starts_with("did:"))
}

/// The Family agents this bundle knows, who may see its board and whose boards it reads.
fn peers(friends: &[FriendRecord]) -> impl Iterator<Item = &FriendRecord> {
    friends
        .iter()
        .filter(|f| f.trust_level == Trust::Family && is_agent(f))
}

/// A person's ids, hashed: two agents that know the same person find a mark in common, and neither
/// tells the other an id it didn't have.
fn marks(friend: &FriendRecord) -> impl Iterator<Item = String> {
    let ids = friend.external_ids.iter().map(|e| e.external_id.trim());
    ids.filter(|id| !id.is_empty())
        .map(|id| format!("{:x}", Sha256::digest(id.to_lowercase())))
}

fn first(friend: &FriendRecord) -> Option<String> {
    friend.name.split_whitespace().next().map(str::to_string)
}

/// The Family people that a peer who `serves` those marks serves too: their records' ids and
/// their first names.
pub(super) fn both(friends: &[FriendRecord], serves: &[String]) -> (Vec<String>, Vec<String>) {
    let served = friends.iter().filter(|f| {
        !is_agent(f)
            && f.trust_level == Trust::Family
            && marks(f).any(|mark| serves.contains(&mark))
    });
    served
        .filter_map(|f| Some((f.id.clone(), first(f)?)))
        .unzip()
}

/// Those first names, without any that someone else here has as well: a quote says only a first
/// name.
fn shared(friends: &[FriendRecord], serves: &[String]) -> Vec<String> {
    let (ids, names) = both(friends, serves);
    let others = friends
        .iter()
        .filter(|f| !is_agent(f) && !ids.contains(&f.id));
    let others: Vec<_> = others.filter_map(first).collect();
    let names = names.into_iter();
    names.filter(|name| !others.contains(name)).collect()
}

/// What `line` quotes one of `people` saying, and nothing else on it. The sentence up to the quote
/// must name them and nobody else, so that no one else's words go out as theirs.
fn words(line: &str, people: &[String]) -> Option<String> {
    let pieces: Vec<&str> = line.split(['"', '\u{201c}', '\u{201d}']).collect();
    // Each with the quote after it, if that closes on this line.
    let closed = &pieces[..(pieces.len() - 1) / 2 * 2];
    closed.as_chunks().0.iter().find_map(|[before, said]| {
        let sentence = before.rsplit(". ").next()?;
        let mut names = sentence
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.starts_with(char::is_uppercase));
        let name = names.next().filter(|_| names.next().is_none())?;
        let theirs = people.iter().any(|p| p == name) && said.split_whitespace().count() > 2;
        theirs.then(|| format!("{name}: \"{said}\""))
    })
}

fn row(id: &str, dir: &Path, people: &[String], redactor: &SecretRedactor) -> Option<Row> {
    let page = Page::read(dir)?;
    let clean = |text: &str| redactor.redact(text.trim());
    let log = std::fs::read_to_string(dir.join("log.md")).unwrap_or_default();
    let quoted = page.body.lines().chain(log.lines().rev());
    Some(Row {
        id: id.into(),
        title: clean(&page.field("title").unwrap_or_default()),
        status: clean(&page.field("status").unwrap_or_default()),
        next: clean(page.next_step().unwrap_or_default()),
        waiting: page
            .body
            .lines()
            .filter(|l| l.starts_with('|'))
            .filter(|l| {
                let mut cells = l.split('|').map(str::trim);
                cells.any(|cell| matches!(cell, "blocked" | "in review"))
            })
            .map(clean)
            .collect(),
        said: quoted
            .filter_map(|line| words(line, people))
            .take(SAID)
            .map(|said| clean(&said))
            .collect(),
    })
}

/// Whether `text` names someone on record here who is not one of `people`.
fn names_others(text: &str, friends: &[FriendRecord], people: &[String]) -> bool {
    let names = friends
        .iter()
        .filter(|f| !is_agent(f))
        .filter_map(|f| f.name.split_whitespace().next());
    // A person types a name in any case, and a stranger's record may have one of theirs in another.
    let people: Vec<String> = people.iter().map(|p| p.to_lowercase()).collect();
    let others: Vec<String> = names
        .map(str::to_lowercase)
        .filter(|name| !people.contains(name))
        .collect();
    text.split(|c: char| !c.is_alphanumeric())
        .any(|word| others.contains(&word.to_lowercase()))
}

/// A lesson as a peer may have it: without what anyone quoted on it said, unless both agents serve
/// them, and not at all if it names someone on record here whom the peer doesn't serve.
fn lesson(line: &str, friends: &[FriendRecord], people: &[String]) -> Option<String> {
    if names_others(line, friends, people) {
        return None;
    }
    let theirs = words(line, people).unwrap_or_default();
    let pieces = line.split(['"', '\u{201c}', '\u{201d}']).enumerate();
    let kept = pieces.map(|(i, piece)| match i % 2 {
        0 => piece.to_string(),
        _ if piece.split_whitespace().count() > 2 && !theirs.contains(piece) => "…".into(),
        _ => format!("\"{piece}\""),
    });
    Some(kept.collect())
}

/// What the owner keeps off every board: `senses.a2a.keepOffBoard` in `agent.json`, a list where
/// `job/` is everything on that track and any other entry is a word or a name. `None` when it
/// can't be read, and then everything stays off: what it says to hold back is unknown.
struct KeptOff(Option<Vec<String>>);

impl KeptOff {
    fn read(bundle_root: &Path) -> Self {
        let list = || {
            let raw = std::fs::read(bundle_root.join("agent.json")).ok()?;
            let agent: Value = serde_json::from_slice(&raw).ok()?;
            match &agent["senses"]["a2a"]["keepOffBoard"] {
                Value::Null => Some(Vec::new()),
                list => serde_json::from_value(list.clone()).ok(),
            }
        };
        Self(list())
    }

    /// Whether `text` says one of them, in any case and however it is wrapped or punctuated.
    fn covers(&self, text: &str) -> bool {
        let Some(list) = &self.0 else { return true };
        let (words, text) = (plain(text), text.to_lowercase());
        list.iter()
            .map(|kept| kept.trim().to_lowercase())
            .any(|kept| {
                if kept.len() > 1 && kept.ends_with('/') {
                    let mut found = text.match_indices(&kept);
                    return found.any(|(at, _)| {
                        !text[..at].ends_with(|c: char| c.is_alphanumeric() || "-_".contains(c))
                    });
                }
                let kept = plain(&kept);
                !kept.trim().is_empty() && words.contains(&kept)
            })
    }
}

/// Leaves this agent's board for each Family peer where the A2A sense reads it: the cards touched
/// in the hours the now board looks back, newest first, with its lessons and the limits people set.
/// What [`KeptOff`] covers is on none of them, and is named beside them for `ouro-v2 peer-board`.
/// Without a change to one of those, a friend or whom a peer serves, nothing is read or written.
/// With no such peer there is no file. `sent` is the boards this turn read, when it could.
pub(crate) fn publish(
    view: &View<'_>,
    now_ms: u64,
    redactor: &SecretRedactor,
    sent: Option<&BTreeMap<String, Vec<String>>>,
    left: &Mutex<Left>,
) {
    let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
    let file = view.bundle_root.join("state/senses/a2a/board.json");
    let friends = BundleFriends::new(view.bundle_root).records();
    let Some(dir) = file
        .parent()
        .filter(|_| peers(&friends).flat_map(dids).next().is_some())
    else {
        let _ = std::fs::remove_file(&file);
        left.from.clear();
        return;
    };
    let since = now_ms.saturating_sub(view.hours.saturating_mul(60 * 60 * 1000));
    let written = |file: &Path| {
        let at = std::fs::metadata(file).ok()?.modified().ok()?;
        u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
    };
    let touched = |dir: &Path| written(&dir.join("task.md")).max(written(&dir.join("log.md")));
    let mut cards: Vec<_> = cards_in(view.bundle_root)
        .into_iter()
        .map(|(id, dir)| (touched(&dir).unwrap_or(0), id, dir))
        .filter(|(at, ..)| *at / 1_000_000 >= since)
        .collect();
    cards.sort_by(|a, b| b.cmp(a));
    if let Some(sent) = sent {
        left.serves.clone_from(sent);
    }
    let mut limits = limits::own(view.bundle_root, &friends, now_ms);
    let kept_off = KeptOff::read(view.bundle_root);
    let from = json!([
        kept_off.0,
        friends,
        limits,
        cards,
        left.serves,
        written(&lessons::file(view.bundle_root))
    ])
    .to_string();
    if from == left.from && file.exists() {
        return;
    }
    // All a card says counts, also what no board shows, so that one kept off by its text is off.
    let (off, cards): (Vec<_>, Vec<_>) = cards.into_iter().partition(|(_, id, dir)| {
        let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap_or_default();
        kept_off.covers(&format!("{id}\n{}\n{}", read("task.md"), read("log.md")))
    });
    let off: Vec<_> = off.into_iter().map(|(_, id, _)| id).collect();
    let mut lessons = lessons::own(view.bundle_root);
    let all = (lessons.len(), limits.len());
    lessons.retain(|line| !kept_off.covers(line));
    limits.retain(|l| {
        let by = l.said_by.as_deref().unwrap_or_default();
        !kept_off.covers(&format!("{} {by} {}", l.about, l.text))
    });
    let kept_off = json!({"by": kept_off.0, "cards": off,
        "lessons": all.0 - lessons.len(), "limits": all.1 - limits.len()});
    let humans = friends
        .iter()
        .filter(|f| f.trust_level == Trust::Family && !is_agent(f));
    let serves: Vec<String> = humans.flat_map(marks).collect();
    let board = |peer: &FriendRecord| {
        let theirs = left.serves.get(&peer.id).map_or(&[][..], Vec::as_slice);
        let people = shared(&friends, theirs);
        let (ids, names) = both(&friends, theirs);
        let mut room = BOARD_BYTES;
        let mut fits = |size: usize| {
            let fits = size <= room;
            room = room.saturating_sub(size);
            fits
        };
        // First, so that no card crowds one out. Whom it is about and who said it are both shared.
        let limits: Vec<Limit> = limits
            .iter()
            .filter(|limit| limit.rests_on.iter().all(|id| ids.contains(id)))
            .filter(|limit| !names_others(&limit.text, &friends, &names))
            .map(|limit| Limit {
                text: redactor.redact(&limit.text),
                ..limit.clone()
            })
            .take_while(|limit| fits(limit.text.len()))
            .collect();
        let rows: Vec<Row> = cards
            .iter()
            .filter_map(|(_, id, dir)| row(id, dir, &people, redactor))
            .take_while(|row| fits(serde_json::to_vec(row).map_or(usize::MAX, |v| v.len())))
            .collect();
        // The room the cards leave.
        let lessons: Vec<String> = lessons
            .iter()
            .filter_map(|line| lesson(line, &friends, &people))
            .map(|line| redactor.redact(&line))
            .take_while(|line| fits(line.len()))
            .collect();
        json!({"cards": rows, "serves": serves, "lessons": lessons, "limits": limits})
    };
    let names: BTreeMap<&str, &str> = peers(&friends)
        .flat_map(|peer| dids(peer).map(|did| (did, peer.name.as_str())))
        .collect();
    let boards: BTreeMap<&str, _> = peers(&friends)
        .flat_map(|peer| {
            let board = board(peer);
            dids(peer).map(move |did| (did, board.clone()))
        })
        .collect();
    // The sense sends a peer its own entry in `boards` and nothing else here.
    let text = json!({"boards": boards, "names": names, "kept_off": kept_off}).to_string();
    let tmp = crate::unique_temp_path(&file);
    let saved = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, text))
        .and_then(|()| std::fs::rename(&tmp, &file));
    if saved.is_ok() {
        left.from = from;
    } else {
        // Messages go without a board until the next step tries again: the last one may show what
        // is kept off now.
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&file);
    }
}

/// The newest board from each Family agent, on a turn only Family reads. Copies of one agent, or
/// one that changed its key, may sign as several DIDs: a friend has one board, the newest.
pub(crate) fn boards(view: &View<'_>) -> Vec<Board> {
    if !view.whole {
        return Vec::new();
    }
    let friends = BundleFriends::new(view.bundle_root).records();
    let mut newest: BTreeMap<String, Board> = BTreeMap::new();
    for mut sent in view.arc.peer_boards().unwrap_or_default() {
        let from = |f: &&FriendRecord| {
            let ids = &f.external_ids;
            ids.iter().any(|e| e.matches("a2a", &sent.peer, None))
        };
        let Some(peer) = peers(&friends).find(from) else {
            continue;
        };
        let Ok(rows) = serde_json::from_value(sent.board["cards"].take()) else {
            continue;
        };
        let mut board = Board {
            who: peer.name.clone(),
            friend_id: peer.id.clone(),
            at_ms: sent.at_ms,
            heard_ms: sent.heard_ms,
            rows,
            // One that has none, or an older peer, sends none.
            serves: serde_json::from_value(sent.board["serves"].take()).unwrap_or_default(),
            lessons: serde_json::from_value(sent.board["lessons"].take()).unwrap_or_default(),
            rulings: serde_json::from_value(sent.board["limits"].take()).unwrap_or_default(),
        };
        if let Some(other) = newest.remove(&peer.id) {
            let heard_ms = board.heard_ms.max(other.heard_ms);
            if other.at_ms > board.at_ms {
                board = other;
            }
            board.heard_ms = heard_ms;
        }
        newest.insert(peer.id.clone(), board);
    }
    newest.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::KeptOff;

    #[test]
    fn a_kind_of_work_is_told_by_its_track_or_its_name() {
        let covers = |kept: &str, text: &str| KeptOff(Some(vec![kept.into()])).covers(text);
        for (kept, text) in [
            ("job/", "job/review\n"),
            ("Job/", "- See job/review before the talk."),
            ("Blue Harbor", "at BLUE\n  harbor's office"),
            ("blue-harbor", "Ask Blue Harbor."),
            (" Ed ", "Ed said no"),
        ] {
            assert!(covers(kept, text), "{kept} in {text}");
        }
        for (kept, text) in [
            ("job/", "home/job\nA job well done"),
            ("job/", "side-job/shed"),
            ("Ed", "We need the edge"),
            ("Blue Harbor", "The harbor is blue"),
            ("", "anything"),
            ("/", "and/or"),
        ] {
            assert!(!covers(kept, text), "{kept} in {text}");
        }
        assert!(!KeptOff(Some(Vec::new())).covers("job/review"));
        assert!(KeptOff(None).covers("anything"));
    }
}
