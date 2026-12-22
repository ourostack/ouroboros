//! Agents of one Family see each other's boards: the cards each is working on, as it left them.
//!
//! A board travels with the messages the agents already send each other, signed and sealed with the
//! text, so nothing polls and no machine has to answer for the other to look. [`publish`] leaves
//! the board where the A2A sense finds it; the peer's daemon reads the newest one back from its
//! own journal with [`boards`]. What is on it is information: nobody waits for it, and only its
//! owner writes it. It says what a card says, never what someone said in a chat.

use super::now_board::View;
use super::related::{Page, cards_in, quote};
use ouro_core::Trust;
use ouro_core::redact::SecretRedactor;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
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
    /// Lines on the card that quote a person.
    pub said: Vec<String>,
}

/// What one peer was working on when it last wrote.
pub(crate) struct Board {
    pub who: String,
    pub friend_id: String,
    pub at_ms: u64,
    pub rows: Vec<Row>,
}

/// The Family agents this bundle knows, who may see its board and whose boards it reads.
fn peers(friends: &[FriendRecord]) -> impl Iterator<Item = &FriendRecord> {
    friends
        .iter()
        .filter(|f| f.trust_level == Trust::Family && f.kind.as_deref() == Some("agent"))
}

fn row(id: &str, dir: &Path, people: &[String], redactor: &SecretRedactor) -> Option<Row> {
    let page = Page::read(dir)?;
    let clean = |text: &str| redactor.redact(text.trim());
    let log = std::fs::read_to_string(dir.join("log.md")).unwrap_or_default();
    let quoted = page.body.lines().chain(log.lines().rev());
    Some(Row {
        id: id.into(),
        title: clean(page.field("title").unwrap_or_default()),
        status: clean(page.field("status").unwrap_or_default()),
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
            .filter(|line| quote(line, people).is_some())
            .take(SAID)
            .map(clean)
            .collect(),
    })
}

/// Leaves this agent's board for its Family peers where the A2A sense reads it: the cards touched
/// in the hours the now board looks back, newest first. With no such peer there is no file.
pub(crate) fn publish(view: &View<'_>, now_ms: u64, redactor: &SecretRedactor) {
    let file = view.bundle_root.join("state/senses/a2a/board.json");
    let friends = BundleFriends::new(view.bundle_root).records();
    let to: Vec<&str> = peers(&friends)
        .flat_map(|f| &f.external_ids)
        .map(|e| e.external_id.as_str())
        .filter(|id| id.starts_with("did:"))
        .collect();
    let Some(dir) = file.parent().filter(|_| !to.is_empty()) else {
        let _ = std::fs::remove_file(&file);
        return;
    };
    let since = now_ms.saturating_sub(view.hours.saturating_mul(60 * 60 * 1000));
    let touched = |dir: &Path| {
        let times = ["task.md", "log.md"].into_iter().filter_map(|name| {
            let at = std::fs::metadata(dir.join(name)).ok()?.modified().ok()?;
            u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
        });
        times.max().unwrap_or(0)
    };
    let mut cards: Vec<_> = cards_in(view.bundle_root)
        .into_iter()
        .map(|(id, dir)| (touched(&dir), id, dir))
        .filter(|(at, ..)| *at >= since)
        .collect();
    cards.sort_by(|a, b| b.cmp(a));
    let people = super::related::people(&friends);
    let mut room = BOARD_BYTES;
    let rows: Vec<Row> = cards
        .iter()
        .filter_map(|(_, id, dir)| row(id, dir, &people, redactor))
        .take_while(|row| {
            let size = serde_json::to_vec(row).map_or(usize::MAX, |v| v.len());
            let fits = size <= room;
            room = room.saturating_sub(size);
            fits
        })
        .collect();
    let text = json!({"to": to, "board": {"cards": rows}}).to_string();
    // What was left there last goes on serving if this fails; the next step writes again.
    let tmp = crate::unique_temp_path(&file);
    let left = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, text))
        .and_then(|()| std::fs::rename(&tmp, &file));
    if left.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The newest board from each peer that is a Family agent here, on a turn only Family reads.
pub(crate) fn boards(view: &View<'_>) -> Vec<Board> {
    if !view.whole {
        return Vec::new();
    }
    let friends = BundleFriends::new(view.bundle_root).records();
    let sent = view.arc.peer_boards().unwrap_or_default();
    sent.into_iter()
        .filter_map(|(did, at_ms, mut board)| {
            let from = |f: &&FriendRecord| {
                let ids = &f.external_ids;
                ids.iter().any(|e| e.matches("a2a", &did, None))
            };
            let peer = peers(&friends).find(from)?;
            let rows = board["cards"].take();
            Some(Board {
                who: peer.name.clone(),
                friend_id: peer.id.clone(),
                at_ms,
                rows: serde_json::from_value(rows).ok()?,
            })
        })
        .collect()
}
