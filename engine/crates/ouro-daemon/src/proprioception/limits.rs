//! The limits people and agents set ("not before the 4th", "don't message Sam"), in every turn that
//! only Family reads, whoever or whatever started it: a chat, another agent's message, a
//! scheduled task, a monitor, a habit.
//!
//! friends keeps them as stated impressions. Its picture of a room can show limits about people
//! there, but leaves out agents. A Family turn reads both here, even without a room. A Family
//! peer's limits about people come with its board
//! ([`super::peer_board`]), replaced whole by the next one it sends, so one lifted there goes with
//! its next message, and nothing keeps a copy. It is information; nothing is held.
//!
//! A turn reads them once, as it starts: one that waits for an approval goes on with what it had.

use super::now_board::View;
use super::peer_board::{boards, both, first, is_agent};
use ouro_arc::{format_iso8601_utc, parse_iso8601_utc_ms, without_forgotten};
use ouro_core::redact::SecretRedactor;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

/// One limit, in the words on record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Limit {
    /// Whom it is about.
    pub about: String,
    /// Who said it, when that is someone else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub said_by: Option<String>,
    pub text: String,
    /// When it stops holding, in ISO 8601.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Whether it keeps something from whom it is about, if that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<bool>,
    /// The records here of whom it is about and who said it: a first name can be two people's.
    #[serde(skip)]
    pub rests_on: Vec<String>,
}

/// The time `at` says. A date that can't be read bounds nothing: the limit shows, and the reader
/// judges.
fn ms(at: Option<&str>) -> Option<u64> {
    parse_iso8601_utc_ms(at?).ok()
}

pub(super) enum Audience {
    Turn,
    PeerBoard,
}

/// Every limit in somebody's own words, as friends keeps it.
pub(super) fn stated(bundle_root: &Path) -> impl Iterator<Item = Value> + use<> {
    let files = std::fs::read_dir(bundle_root.join("friends/_impressions"));
    let kept: Vec<Value> = files
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|file| std::fs::read(file.path()).ok())
        .filter_map(|raw| serde_json::from_slice::<Vec<Value>>(&raw).ok())
        .flatten()
        .collect();
    let kept = without_forgotten(kept).into_iter();
    kept.filter(|i| i["kind"] == "limit" && i["basis"] == "stated")
}

fn holds_now(limit: &Value, now_ms: u64) -> bool {
    ms(limit["validFrom"].as_str()).is_none_or(|from| from <= now_ms) && !is_over(limit, now_ms)
}

pub(super) fn is_over(limit: &Value, now_ms: u64) -> bool {
    ms(limit["validUntil"].as_str()).is_some_and(|until| until <= now_ms)
}

/// A local Family turn can name agents as subjects and speakers. A board names only people.
pub(super) fn own(
    bundle_root: &Path,
    friends: &[FriendRecord],
    now_ms: u64,
    audience: Audience,
) -> Vec<Limit> {
    let name = |id: &Value| {
        let friend = friends
            .iter()
            .find(|f| Some(f.id.as_str()) == id.as_str())?;
        let name = first(friend)?;
        if is_agent(friend) {
            if matches!(audience, Audience::PeerBoard) {
                return None;
            }
            if friends.iter().any(|other| {
                other.id != friend.id && other.name.split_whitespace().next() == Some(name.as_str())
            }) {
                return Some(format!("{} (agent, friend_id: {})", friend.name, friend.id));
            }
        }
        Some(name)
    };
    let mut limits: Vec<Limit> = stated(bundle_root)
        .filter(|limit| holds_now(limit, now_ms))
        .filter_map(|i| {
            let (about, by) = (&i["about"]["person"], &i["saidBy"]);
            let other = (by.is_string() && by != about)
                .then(|| name(by).unwrap_or_else(|| "someone else".into()));
            Some(Limit {
                about: name(about)?,
                said_by: other,
                text: i["text"].as_str()?.to_string(),
                until: i["validUntil"].as_str().map(str::to_string),
                secret: i["secret"].as_bool(),
                rests_on: [about, by]
                    .iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect(),
            })
        })
        .collect();
    // The folder lists in any order; the turn and the board read the same each time.
    limits.sort_by(|a, b| {
        (&a.about, &a.text, &a.said_by, &a.until).cmp(&(&b.about, &b.text, &b.said_by, &b.until))
    });
    limits
}

/// What `view`'s turn is told: each limit that holds now, its own and its peers', once, except
/// those friends' picture of the room already gave it in `shown`.
pub(crate) fn told(
    view: &View<'_>,
    shown: &str,
    now_ms: u64,
    redactor: &SecretRedactor,
) -> Option<String> {
    if !view.whole {
        return None;
    }
    let clean = |text: &str| {
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        neutralize_turn_context_tags(&redactor.redact(&line)).into_owned()
    };
    let friends = BundleFriends::new(view.bundle_root).records();
    let own = own(view.bundle_root, &friends, now_ms, Audience::Turn).into_iter();
    let mut limits: Vec<(Limit, String)> = own.map(|limit| (limit, String::new())).collect();
    for board in boards(view) {
        let (_, people) = both(&friends, &board.serves);
        let from = format!(
            " (from the agent {}, as of {})",
            clean(&board.who),
            format_iso8601_utc(board.at_ms)
        );
        let theirs = board.rulings.into_iter();
        limits.extend(
            theirs
                .filter(|l| {
                    std::iter::once(&l.about)
                        .chain(&l.said_by)
                        .all(|n| people.contains(n))
                })
                .filter(|l| ms(l.until.as_deref()).is_none_or(|until| now_ms < until))
                .map(|limit| (limit, from.clone())),
        );
    }
    limits.retain(|(limit, _)| view.shown.limit(limit));
    let mut seen = BTreeSet::new();
    let mut lines = String::new();
    for (limit, from) in limits {
        let (about, words) = (clean(&limit.about), clean(&limit.text));
        // As friends words one in its picture.
        let pictured = shown.lines().any(|line| {
            line.contains(&format!("About {about}"))
                && line.contains(", limit, in ")
                && line.contains(&format!("\"{words}\""))
        });
        if words.is_empty() || pictured {
            continue;
        }
        let by = limit.said_by.map(|by| format!(", {} said", clean(&by)));
        let until = limit.until.map(|until| {
            let until = ms(Some(&until)).map_or(until, format_iso8601_utc);
            format!(", until {}", clean(&until))
        });
        let line = format!(
            "\n- About {about}{}{}: \"{words}\"",
            by.unwrap_or_default(),
            until.unwrap_or_default(),
        );
        if seen.insert(line.clone()) {
            lines.push_str(&line);
            lines.push_str(&from);
        }
    }
    let limits = (!lines.is_empty()).then(|| {
        format!(
            "limits people and agents set, as they stand now. Keep to them in what you send, pass on \
             or plan for the person or agent named, whoever asked, unless the one who set the limit \
             has said otherwise since:{lines}"
        )
    });
    let always = view.shown.always_said().map(str::to_string);
    let told: Vec<String> = limits.into_iter().chain(always).collect();
    (!told.is_empty()).then(|| told.join("\n"))
}
