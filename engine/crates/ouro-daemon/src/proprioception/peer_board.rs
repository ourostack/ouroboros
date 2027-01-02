//! Agents of one Family see each other's boards: the cards each is working on, as it left them.
//!
//! A board travels with the messages the agents already send each other, signed and sealed with the
//! text, so nothing polls and no machine has to answer for the other to look. Just before one goes,
//! [`leave`] puts what [`made`] says now where the A2A sense finds it; the peer's daemon reads the
//! newest one back from its own journal with [`boards`]. What is on it is information: nobody waits
//! for it, and only its owner writes it. It says what a card says, and the limits people set, never
//! what else someone said in a chat, and nothing its owner lists under `senses.a2a.keepOffBoard`.

use super::lessons;
use super::limits::{self, Limit};
use super::now_board::View;
use super::related::{MORE, Page, cards_in, plain};
use super::seals::Seal;
use super::shown::Shown;
use ouro_arc::ArcStore;
use ouro_core::Trust;
use ouro_core::redact::SecretRedactor;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord, sender_among};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// The most a board takes in a message. Chosen by this lane's agent on 2026-12-22: half of what a
/// pre-attachment peer accepts in one request (128 KiB), so that with sealing and the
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

/// Whether another friend file has this DID too and gives it less than Family.
fn held_back(friends: &[FriendRecord], did: &str) -> bool {
    sender_among(friends, "a2a", did).is_some_and(|f| f.trust_level < Trust::Family)
}

/// A person's ids, hashed: two agents that know the same person find a mark in common, and neither
/// tells the other an id it didn't have.
fn marks(friend: &FriendRecord) -> impl Iterator<Item = String> {
    let ids = friend.external_ids.iter().map(|e| e.external_id.trim());
    ids.filter(|id| !id.is_empty())
        .map(|id| format!("{:x}", Sha256::digest(id.to_lowercase())))
}

pub(super) fn first(friend: &FriendRecord) -> Option<String> {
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

/// Retain only what a peer could see, not every log in the look-back window. Which
/// quotations can go with a row depends on whom that particular peer serves.
fn card(id: String, page: &Page, log: &str, redactor: &SecretRedactor) -> (Row, Vec<String>) {
    let clean = |text: &str| redactor.redact(text.trim());
    let quoted = log
        .lines()
        .rev()
        .chain(page.body.lines())
        .filter(|line| line.contains(['"', '\u{201c}', '\u{201d}']))
        .map(str::to_owned)
        .collect();
    let next = page.next_step().map(|(next, more)| match more {
        true => next + MORE,
        false => next,
    });
    let row = Row {
        id,
        title: clean(&page.field("title").unwrap_or_default()),
        status: clean(&page.field("status").unwrap_or_default()),
        next: clean(&next.unwrap_or_default()),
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
        said: Vec::new(),
    };
    (row, quoted)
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
/// `job/` is a track and any other entry is a word or a name. `None` when it can't be read, and
/// then everything stays off: what it says to hold back is unknown.
fn kept_off(bundle_root: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read(bundle_root.join("agent.json")).ok()?;
    let agent: Value = serde_json::from_slice(&raw).ok()?;
    match &agent["senses"]["a2a"]["keepOffBoard"] {
        Value::Null => Some(Vec::new()),
        list => serde_json::from_value(list.clone()).ok(),
    }
}

enum Exclusion {
    Track(String),
    Name {
        words: String,
        unspaced: Option<String>,
    },
}

impl Exclusion {
    fn new(kept: &str) -> Self {
        let kept = kept.trim().to_lowercase();
        // `desk/job/` is where the track `job` is on disk.
        let track = kept.strip_suffix('/').and_then(|t| t.rsplit('/').next());
        if let Some(track) = track.filter(|t| !t.is_empty()) {
            return Self::Track(track.to_owned());
        }
        Self::Name {
            words: plain(&kept),
            // Not every script puts spaces between words.
            unspaced: (!kept.is_ascii()).then_some(kept),
        }
    }

    fn matches(&self, text: &str, words: &str, paths: &[&str]) -> bool {
        match self {
            Self::Track(track) => paths.iter().any(|path| {
                path.strip_suffix(track).is_some_and(|before| {
                    !before.ends_with(|c: char| c.is_alphanumeric() || "-_".contains(c))
                })
            }),
            Self::Name {
                words: name,
                unspaced,
            } => {
                !name.trim().is_empty()
                    && (words.contains(name) || unspaced.as_ref().is_some_and(|s| text.contains(s)))
            }
        }
    }
}

fn goes(text: &str, rules: &mut [(Exclusion, bool)]) -> bool {
    if rules.is_empty() {
        return true;
    }
    let words = plain(text);
    let lower = text.to_lowercase();
    // Only a slash can end a track. Find those positions once, even in a long log.
    let paths: Vec<_> = lower
        .match_indices('/')
        .map(|(at, _)| &lower[..at])
        .collect();
    let mut allowed = true;
    // A single match keeps the item off, but every matching entry counts as used.
    for (rule, used) in rules {
        if (allowed || !*used) && rule.matches(&lower, &words, &paths) {
            *used = true;
            allowed = false;
        }
    }
    allowed
}

/// What each Family peer gets with a message sent now, by its DID: the cards touched in the hours
/// the now board looks back, newest first, the agent's lessons and the limits people set. Beside
/// `boards` are the peers' `names` and what is `kept_off`, which no peer gets.
pub(crate) fn made(
    bundle_root: &Path,
    arc: Option<&ArcStore>,
    hours: u64,
    now_ms: u64,
    redactor: &SecretRedactor,
) -> Value {
    let friends = BundleFriends::new(bundle_root).records();
    let since = now_ms.saturating_sub(hours.saturating_mul(60 * 60 * 1000));
    let written = |file: &Path| {
        let at = std::fs::metadata(file).ok()?.modified().ok()?;
        u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
    };
    let touched = |dir: &Path| written(&dir.join("task.md")).max(written(&dir.join("log.md")));
    let mut cards: Vec<_> = cards_in(bundle_root)
        .into_iter()
        .map(|(id, dir)| (touched(&dir).unwrap_or(0), id, dir))
        .filter(|(at, ..)| *at >= since)
        .collect();
    cards.sort_by(|a, b| b.cmp(a));
    let mut limits = limits::own(bundle_root, &friends, now_ms, limits::Audience::PeerBoard);
    let mut lessons = lessons::own(bundle_root);

    let list = kept_off(bundle_root);
    let mut rules: Vec<_> = list
        .iter()
        .flatten()
        .map(|entry| (Exclusion::new(entry), false))
        .collect();
    let mut off = Vec::new();
    let mut candidates = Vec::new();
    let has_peers = peers(&friends).next().is_some();
    for (_, id, dir) in cards {
        if list.is_none() {
            off.push(id);
            continue;
        }
        // Only publish the bytes we checked. A missing log is normal; an unreadable one
        // might hide an exclusion, even if nothing from it would appear on the board.
        let read = |file: &str| match std::fs::read_to_string(dir.join(file)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
            result => result.ok(),
        };
        let (task, log) = (read("task.md"), read("log.md"));
        let readable = task.is_some() && log.is_some();
        // Even on a failed read the id and the readable part still count toward `unused`.
        let (task, log) = (task.unwrap_or_default(), log.unwrap_or_default());
        let allowed = rules.is_empty() || goes(&format!("{id}\n{task}\n{log}"), &mut rules);
        if !allowed {
            off.push(id);
        } else if has_peers && let Some(page) = Page::parse(&task) {
            let (row, quoted) = card(id, &page, &log, redactor);
            candidates.push((row, quoted, readable));
        }
    }
    let all = (lessons.len(), limits.len());
    // Nor does anything from a sealed place go, or what says nothing of where it is from: a card
    // and a lesson never do.
    let may = match arc {
        Some(arc) => Shown::to_peers(arc, bundle_root),
        None => Shown::default(),
    };
    let sealed = may.any_sealed() || arc.is_none() && Seal::for_peers(bundle_root).is_some();
    if sealed {
        lessons.clear();
        off.extend(candidates.drain(..).map(|(row, ..)| row.id));
        limits.retain(|limit| arc.is_some() && may.limit(limit));
    }
    lessons.retain(|line| list.is_some() && goes(line, &mut rules));
    limits.retain(|l| {
        let by = l.said_by.as_deref().unwrap_or_default();
        list.is_some() && goes(&format!("{} {by} {}", l.about, l.text), &mut rules)
    });
    let unused: Vec<_> = list
        .iter()
        .flatten()
        .zip(rules)
        .filter_map(|(entry, (_, used))| (!used).then_some(entry))
        .collect();
    let kept_off = json!({"by": list, "unused": unused, "cards": off,
        "lessons": all.0 - lessons.len(), "limits": all.1 - limits.len()});

    let sent = arc.map_or_else(Vec::new, |arc| newest(arc, &friends));
    let humans = friends
        .iter()
        .filter(|f| f.trust_level == Trust::Family && !is_agent(f));
    let serves: Vec<String> = humans.flat_map(marks).collect();
    let board = |peer: &FriendRecord| {
        let theirs = sent.iter().find(|b| b.friend_id == peer.id);
        let theirs = theirs.map_or(&[][..], |b| b.serves.as_slice());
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
        let mut rows = Vec::new();
        for (base, quoted, readable) in &candidates {
            let row = Row {
                said: quoted
                    .iter()
                    .filter_map(|line| words(line, &people))
                    .take(SAID)
                    .map(|said| redactor.redact(said.trim()))
                    .collect(),
                ..base.clone()
            };
            // The old board counted a card with an unreadable log as if the log were
            // empty. Reserve that same space so withholding it can't expose older work.
            if !fits(serde_json::to_vec(&row).map_or(usize::MAX, |v| v.len())) {
                break;
            }
            if *readable {
                rows.push(row);
            }
        }
        // The room the cards leave.
        let lessons: Vec<String> = lessons
            .iter()
            .filter_map(|line| lesson(line, &friends, &people))
            .map(|line| redactor.redact(&line))
            .take_while(|line| fits(line.len()))
            .collect();
        json!({"cards": rows, "serves": serves, "lessons": lessons, "limits": limits})
    };
    let mut boards = BTreeMap::new();
    let mut names = BTreeMap::new();
    for peer in peers(&friends) {
        let board = board(peer);
        for did in dids(peer).filter(|did| !held_back(&friends, did)) {
            boards.insert(did, board.clone());
            names.insert(did, &peer.name);
        }
    }
    json!({"boards": boards, "names": names, "kept_off": kept_off})
}

/// Leaves `made`'s boards where the A2A sense reads them. With no Family peer there is no file.
pub(crate) fn leave(bundle_root: &Path, made: &Value) {
    let file = bundle_root.join("state/senses/a2a/board.json");
    let boards = made["boards"].as_object().filter(|b| !b.is_empty());
    let saved = boards.zip(file.parent()).is_some_and(|(boards, dir)| {
        let tmp = crate::unique_temp_path(&file);
        let saved = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&tmp, json!({"boards": boards}).to_string()))
            .and_then(|()| std::fs::rename(&tmp, &file));
        if saved.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        saved.is_ok()
    });
    if !saved && std::fs::remove_file(&file).is_err() && file.exists() {
        // An older one may show what is kept off now.
        let _ = std::fs::write(&file, "{}");
    }
}

/// The newest board from each Family agent, on a turn only Family reads. Copies of one agent, or
/// one that changed its key, may sign as several DIDs: a friend has one board, the newest.
pub(crate) fn boards(view: &View<'_>) -> Vec<Board> {
    if !view.whole {
        return Vec::new();
    }
    newest(view.arc, &BundleFriends::new(view.bundle_root).records())
}

fn newest(arc: &ArcStore, friends: &[FriendRecord]) -> Vec<Board> {
    let mut newest: BTreeMap<String, Board> = BTreeMap::new();
    for mut sent in arc.peer_boards().unwrap_or_default() {
        let from = |f: &&FriendRecord| {
            let ids = &f.external_ids;
            ids.iter().any(|e| e.matches("a2a", &sent.peer, None))
        };
        if held_back(friends, &sent.peer) {
            continue;
        }
        let Some(peer) = peers(friends).find(from) else {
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Exclusion, goes, made};
    use ouro_core::redact::SecretRedactor;
    use serde_json::json;

    #[test]
    fn an_unreadable_log_neither_frees_board_space_nor_counts_as_an_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["friends", "psyche", "desk/home/new", "desk/home/old"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let peer = "did:test:peer";
        std::fs::write(
            root.join("friends/peer.json"),
            json!({
                "id":"peer", "name":"Peer", "kind":"agent", "trustLevel":"family",
                "externalIds":[{"provider":"a2a","externalId":peer}]
            })
            .to_string(),
        )
        .unwrap();
        let lesson = "- Check the weather before planning the next trip.";
        std::fs::write(root.join("psyche/TACIT.md"), lesson).unwrap();
        let older = root.join("desk/home/old/task.md");
        std::fs::write(&older, "---\ntitle: Older\n---\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&older)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400))
            .unwrap();
        let newest = |next: &str| {
            std::fs::write(
                root.join("desk/home/new/task.md"),
                format!("---\ntitle: Newer\n---\n**Next step:** {next}\n"),
            )
            .unwrap();
        };
        let redactor = SecretRedactor::new();
        let read = || made(root, None, 24, 0, &redactor);
        let rules = |list: serde_json::Value| {
            std::fs::write(
                root.join("agent.json"),
                json!({"senses":{"a2a":{"keepOffBoard":list}}}).to_string(),
            )
            .unwrap();
        };
        newest(&"oar ".repeat(super::BOARD_BYTES / 4));
        rules(json!([]));
        let full = read();
        assert_eq!(
            full["boards"][peer],
            json!({"cards":[], "serves":[], "lessons":[], "limits":[]})
        );
        std::fs::write(root.join("desk/home/new/log.md"), [0xff]).unwrap();
        assert_eq!(read(), full);

        // With space left, only the unreadable card disappears. A real rule match still
        // keeps the named card out of the budget and is the only thing counted as such.
        rules(json!(["Missing", "Newer"]));
        let matched = read();
        assert_eq!(matched["kept_off"]["cards"], json!(["home/new"]));
        assert_eq!(matched["kept_off"]["unused"], json!(["Missing"]));
        rules(json!([]));
        newest("Paint it.");
        let small = read();
        assert_eq!(
            small["boards"][peer]["cards"],
            json!([{
                "id":"home/old", "title":"Older", "status":"", "next":"", "waiting":[], "said":[]
            }])
        );
        assert_eq!(small["boards"][peer]["lessons"], json!([lesson]));
        assert_eq!(small["kept_off"]["cards"], json!([]));
        assert_eq!(matched["boards"], small["boards"]);
    }

    #[test]
    fn adding_exclusions_does_not_prepare_the_desk_again_for_each_rule() {
        use super::super::related::PLAIN_BYTES;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let task = "---\ntitle: Boat\nstatus: processing\n---\n";
        let log = "Checked the paint and brushes.\n".repeat(2_000);
        let lesson = "- Check the tide before calling the harbour.";
        let limit = "No phone calls after sunset.";
        let mut bytes = lesson.len() + format!("Pat  {limit}").len();
        for i in 0..64 {
            let id = format!("home/boat{i}");
            let card = root.join("desk").join(&id);
            std::fs::create_dir_all(&card).unwrap();
            std::fs::write(card.join("task.md"), task).unwrap();
            std::fs::write(card.join("log.md"), &log).unwrap();
            bytes += id.len() + task.len() + log.len() + 2;
        }
        std::fs::create_dir(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/TACIT.md"), lesson).unwrap();
        std::fs::create_dir_all(root.join("friends/_impressions")).unwrap();
        std::fs::write(
            root.join("friends/pat.json"),
            r#"{"id":"pat","name":"Pat","kind":"human","trustLevel":"family"}"#,
        )
        .unwrap();
        std::fs::write(root.join("friends/_impressions/pat.json"), json!([{
            "kind":"limit", "basis":"stated", "about":{"person":"pat"}, "saidBy":"pat", "text":limit
        }]).to_string()).unwrap();
        let rules: Vec<_> = (0..95).map(|i| format!("missing {i}")).collect();
        let redactor = SecretRedactor::new();
        for list in [&rules[..1], &rules[..]] {
            std::fs::write(
                root.join("agent.json"),
                json!({"senses":{"a2a":{"keepOffBoard":list}}}).to_string(),
            )
            .unwrap();
            PLAIN_BYTES.set(0);
            let made = made(root, None, 24, 0, &redactor);
            let prepared = PLAIN_BYTES.get();
            assert_eq!(
                made["kept_off"],
                json!({"by":list, "unused":list, "cards":[], "lessons":0, "limits":0})
            );
            // One pass over the inputs and one over the rules, even when every rule misses.
            assert_eq!(
                prepared,
                bytes + list.iter().map(String::len).sum::<usize>(),
                "{} rules normalized {prepared} bytes for {bytes} bytes of work",
                list.len()
            );
        }
    }

    // The rules at 099df4ea, including the order of splitting and lowercasing. Keep this
    // independent of both the board matcher and related::plain.
    fn original_says(text: &str, kept: &str) -> bool {
        fn plain(text: &str) -> String {
            let mut out = String::from(" ");
            for word in text.split(|c: char| !c.is_alphanumeric()) {
                if !word.is_empty() {
                    out.push_str(&word.to_lowercase());
                    out.push(' ');
                }
            }
            out
        }
        let (words, text) = (plain(text), text.to_lowercase());
        let kept = kept.trim().to_lowercase();
        let track = kept.strip_suffix('/').and_then(|t| t.rsplit('/').next());
        if let Some(track) = track.filter(|t| !t.is_empty()) {
            let track = format!("{track}/");
            let mut found = text.match_indices(&track);
            return found.any(|(at, _)| {
                !text[..at].ends_with(|c: char| c.is_alphanumeric() || "-_".contains(c))
            });
        }
        let name = plain(&kept);
        let unspaced = !kept.is_ascii() && text.contains(&kept);
        !name.trim().is_empty() && (words.contains(&name) || unspaced)
    }

    #[test]
    fn exclusions_agree_with_says_for_cards_lessons_limits_and_unused_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "friends/pat.json",
            r#"{"id":"pat","name":"Pat","kind":"human","trustLevel":"family","externalIds":[]}"#,
        );
        let redactor = SecretRedactor::new();
        let entries = [
            "Job/",
            "desk/job/",
            " Blue Harbor ",
            "blue-harbor",
            "Harbor",
            "藍港",
            "Ed",
            "ΟΣ",
            "İ",
            "",
            "/",
            "desk/job/",
            "missing",
            "missing",
            "Boat",
            "tide",
            "Pat",
        ];
        for text in [
            "JOB/review",
            "desk/job/offer",
            "side-job/review",
            "_job/work",
            "étjob/work",
            "side-job/offer and job/review",
            "at BLUE—Harbor's office",
            "a Blue\nHarbor office",
            "在藍港辦公室",
            "the edge",
            "Ed",
            "ΟΣ",
            "İ",
            "nothing here",
        ] {
            let task = "---\ntitle: Boat\nstatus: processing\n---\n";
            let card = format!("home/boat\n{task}\n{text}");
            let lesson = format!(
                "- Check the tide before visiting {}.",
                text.replace('\n', " ")
            );
            let limit = format!("Pat  {text}");
            write("desk/home/boat/task.md", task);
            write("desk/home/boat/log.md", text);
            write("psyche/TACIT.md", &lesson);
            write("friends/_impressions/pat.json", &json!([{
                "kind": "limit", "basis": "stated", "about": {"person":"pat"}, "saidBy":"pat", "text":text
            }]).to_string());
            for list in
                std::iter::once(entries.as_slice()).chain(entries.iter().map(std::slice::from_ref))
            {
                write(
                    "agent.json",
                    &json!({"senses":{"a2a":{"keepOffBoard":list}}}).to_string(),
                );
                let off = &made(root, None, 24, 0, &redactor)["kept_off"];
                let excluded = |line: &str| list.iter().any(|entry| original_says(line, entry));
                let unused: Vec<_> = list
                    .iter()
                    .filter(|entry| {
                        ![&card, &lesson, &limit]
                            .iter()
                            .any(|line| original_says(line, entry))
                    })
                    .collect();
                let cards: Vec<_> = excluded(&card).then_some("home/boat").into_iter().collect();
                assert_eq!(
                    off,
                    &json!({"by":list, "unused":unused, "cards":cards,
                    "lessons":usize::from(excluded(&lesson)), "limits":usize::from(excluded(&limit))}),
                    "{text}: {list:?}"
                );
            }
        }
        for config in ["{", r#"{"senses":{"a2a":{"keepOffBoard":[12]}}}"#] {
            write("agent.json", config);
            let off = &made(root, None, 24, 0, &redactor)["kept_off"];
            assert_eq!(
                off,
                &json!({"by":null,"unused":[],"cards":["home/boat"],"lessons":1,"limits":1})
            );
        }
    }

    #[test]
    fn a_kind_of_work_is_told_by_its_track_or_its_name() {
        let says = |text: &str, kept: &str| !goes(text, &mut [(Exclusion::new(kept), false)]);
        for (kept, text) in [
            ("job/", "job/review\n"),
            ("desk/job/", "job/review\n"),
            ("藍港", "在藍港辦公室"),
            ("Job/", "- See job/review before the talk."),
            ("Blue Harbor", "at BLUE\n  harbor's office"),
            ("blue-harbor", "Ask Blue Harbor."),
            (" Ed ", "Ed said no"),
        ] {
            assert!(says(text, kept), "{kept} in {text}");
        }
        for (kept, text) in [
            ("job/", "home/job\nA job well done"),
            ("job/", "side-job/shed"),
            ("Ed", "We need the edge"),
            ("Blue Harbor", "The harbor is blue"),
            ("", "anything"),
            ("/", "and/or"),
        ] {
            assert!(!says(text, kept), "{kept} in {text}");
        }
    }

    /// A second file with the peer's DID gives it less, so nothing goes to it, whichever is first.
    #[test]
    fn a_did_another_file_shuts_out_gets_no_board() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("friends")).unwrap();
        let write = |file: &str, trust: &str, state: &str, did: &str| {
            let ids = json!([{"provider":"a2a","externalId":did}]);
            std::fs::write(
                root.join("friends").join(file),
                json!({"id":file, "name":file, "kind":"agent", "trustLevel":trust,
                    "admissionState":state, "externalIds":ids})
                .to_string(),
            )
            .unwrap();
        };
        write("a.json", "family", "active", "did:test:shared");
        write("m.json", "family", "active", "did:test:own");
        write("z.json", "stranger", "revoked", "did:test:shared");
        let made = made(root, None, 24, 0, &SecretRedactor::new());
        let boards = made["boards"].as_object().unwrap();
        assert_eq!(boards.keys().collect::<Vec<_>>(), ["did:test:own"]);
    }
}
