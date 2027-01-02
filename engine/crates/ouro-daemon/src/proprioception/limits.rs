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
//! With them comes what the one who set each has written since. An agent that saw only the limit
//! kept to one its person had long shown was over.
//!
//! A turn reads them once, as it starts: one that waits for an approval goes on with what it had.

use super::now_board::{Labels, View};
use super::peer_board::{boards, both, first, is_agent};
use super::shown::plain;
use ouro_arc::{Place, format_iso8601_utc, parse_iso8601_utc_ms, without_forgotten};
use ouro_core::cut::cut;
use ouro_core::redact::SecretRedactor;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord, StaticFriends};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const UNTIL: &str = "until what the one who set the limit has said or done since shows it is over";

/// Said after [`UNTIL`] when somebody has written since. Without it, GPT kept silent in 9 of 10
/// answers on a real wish, though its person wrote daily, because what the wish waited for hadn't
/// happened (2 January 2027). With it, two models saw a limit was over in 60 of 60 and kept to one
/// that stood in 140 of 140. Where nobody has written it would only take room.
const AS_WHEN: &str = ", as when they asked you not to write and then talk with you day after \
     day, even if what it was waiting for hasn't happened";
/// How many of somebody's latest messages are shown. Three, with the count, were enough in that
/// trial. Other numbers weren't tried.
const LATEST: usize = 3;
/// How much of each, in characters. A guess from 2 January 2027: a text message mostly fits.
const WORDS: usize = 160;
/// friends can note a message just before it is filed here, by 0.7 s in the one case seen (2
/// January 2027). Ten seconds keep the message that set a limit from counting as one since.
const SAME_MESSAGE_MS: u64 = 10_000;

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
    /// When it was last said, or else noted, in ISO 8601.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_at: Option<String>,
    /// Whether it keeps something from whom it is about, if that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<bool>,
    /// The records here of whom it is about and who said it: a first name can be two people's.
    #[serde(skip)]
    pub rests_on: Vec<String>,
    /// The record here of who set it.
    #[serde(skip)]
    pub set_by: Option<String>,
}

/// When the kept `limit` was last said, or when it was noted if that isn't on record.
fn set_at(limit: &Value) -> Option<String> {
    let heard = limit["evidence"].as_array().into_iter().flatten();
    let said = heard.map(|e| &e["at"]).chain([&limit["saidAt"]]);
    let said = said.filter_map(|at| ms(at.as_str())).max();
    said.or_else(|| ms(limit["formedAt"].as_str()))
        .map(format_iso8601_utc)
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
                set_at: set_at(&i),
                secret: i["secret"].as_bool(),
                rests_on: [about, by]
                    .iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect(),
                set_by: by.as_str().map(str::to_string),
            })
        })
        .collect();
    // The folder lists in any order; the turn and the board read the same each time.
    limits.sort_by(|a, b| {
        (&a.about, &a.text, &a.said_by, &a.until).cmp(&(&b.about, &b.text, &b.said_by, &b.until))
    });
    limits
}

/// What each of `setters` (by record, with their name and when their limits were set) has
/// written since, in any chat that may be shown here. Somebody silent has no line. This chat's
/// messages count, but its history has their words. Only this machine's messages are known.
fn since(
    view: &View<'_>,
    friends: Vec<FriendRecord>,
    setters: &BTreeMap<String, (String, BTreeSet<u64>)>,
    clean: impl Fn(&str) -> String,
) -> String {
    let Some(from) = setters.values().filter_map(|(_, set)| set.first()).min() else {
        return String::new();
    };
    let dids = BundleFriends::new(view.bundle_root);
    let friends = StaticFriends(friends);
    let labels = Labels::new(view.arc, view.bundle_root);
    let (mut who, mut may_show) = (BTreeMap::new(), BTreeMap::new());
    let mut theirs: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for written in view.arc.written_since(*from).unwrap_or_default() {
        let sender = (
            written.transport.clone(),
            written.sender.clone(),
            written.tenant.clone(),
        );
        let friend = who.entry(sender).or_insert_with_key(|(on, id, tenant)| {
            let now = friends.lookup_in_tenant(on, id, tenant.as_deref());
            // As `identity::caller_files` finds a caller.
            let calls: &[_] = match on.as_str() {
                "voice_pstn" => &["voice", "imessage"],
                _ => &[],
            };
            let now = now.or_else(|| calls.iter().find_map(|on| friends.lookup(on, id)));
            Some(
                now.or_else(|| friends.lookup(on, &dids.current_did(id)?))?
                    .id,
            )
        });
        let Some((id, (_, set))) = friend.as_ref().and_then(|id| setters.get_key_value(id)) else {
            continue;
        };
        let may_show = may_show
            .entry(written.chat.clone())
            .or_insert_with_key(|chat| view.shown.place(&Place::Chat(chat.clone())));
        if set
            .first()
            .is_some_and(|at| written.at_ms > at + SAME_MESSAGE_MS)
            && *may_show
        {
            theirs.entry(id.clone()).or_default().push(written);
        }
    }
    let here = plain(view.session);
    let mut lines = String::new();
    for (id, (name, set)) in setters {
        let (Some(written), Some(first), Some(last)) = (theirs.get(id), set.first(), set.last())
        else {
            continue;
        };
        let count = |n: usize, what| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let after = |at: u64| {
            let after = written.iter().filter(|w| w.at_ms > at + SAME_MESSAGE_MS);
            let days: BTreeSet<_> = after.clone().map(|w| w.at_ms / 86_400_000).collect();
            (after.count(), count(days.len(), "day"))
        };
        let (n, days) = after(*first);
        // Somebody can write daily after an old limit, and be silent since a new one.
        let newest = (last > first).then(|| match after(*last) {
            (0, _) => format!(", and none since {}", format_iso8601_utc(*last)),
            (n, days) => format!(", and {n} on {days} since {}", format_iso8601_utc(*last)),
        });
        // told: the count says how many there are beside the latest
        let latest: String = (written.iter().filter(|w| plain(&w.chat) != here))
            .take(LATEST)
            .filter_map(|w| {
                let words = view.arc.words_of(&w.key).ok()??;
                let chat = labels.session(&w.chat);
                let chat = clean(chat.name.as_ref().unwrap_or(&chat.id));
                let at = format_iso8601_utc(w.at_ms);
                Some(format!(
                    "\n  - {at}, {chat}: \"{}\"",
                    cut(&clean(&words), WORDS)
                ))
            })
            .collect();
        lines.push_str(&format!(
            "\n- {} has sent you {} on {days} since {}{}.{}{latest}",
            clean(name),
            count(n, "message"),
            format_iso8601_utc(*first),
            newest.unwrap_or_default(),
            if latest.is_empty() {
                ""
            } else {
                " The latest:"
            },
        ));
    }
    lines
}

/// What `view`'s turn is told: each limit that holds now, its own and its peers', once, except
/// those friends' picture of the room already gave it in `shown`, and what came since.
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
        let (ids, people) = both(&friends, &board.serves);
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
                .map(|mut limit| {
                    let by = limit.said_by.as_ref().unwrap_or(&limit.about);
                    let mut named = ids.iter().zip(&people).filter(|(_, name)| *name == by);
                    // A first name two people have doesn't say whose messages to look for.
                    let only = named.next().filter(|_| named.next().is_none());
                    limit.set_by = only.map(|(id, _)| id.clone());
                    (limit, from.clone())
                }),
        );
    }
    limits.retain(|(limit, _)| view.shown.limit(limit));
    let mut seen = BTreeSet::new();
    let mut lines = String::new();
    let mut setters: BTreeMap<String, (String, BTreeSet<u64>)> = BTreeMap::new();
    for (limit, from) in limits {
        let set_at = ms(limit.set_at.as_deref());
        if let (Some(by), Some(at)) = (&limit.set_by, set_at) {
            let name = limit.said_by.as_ref().unwrap_or(&limit.about);
            let setter = setters.entry(by.clone());
            let (_, set) = setter.or_insert_with(|| (name.clone(), BTreeSet::new()));
            set.insert(at);
        }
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
        let by = by.unwrap_or_default();
        let until = until.unwrap_or_default();
        if seen.insert((about.clone(), by.clone(), until.clone(), words.clone())) {
            let on = set_at.map(|at| format!(", on {}", format_iso8601_utc(at)));
            let on = on.unwrap_or_default();
            lines.push_str(&format!(
                "\n- About {about}{by}{on}{until}: \"{words}\"{from}"
            ));
        }
    }
    let since = since(view, friends, &setters, clean);
    let limits = match (lines.is_empty(), since.is_empty()) {
        (true, true) => None,
        (true, false) => Some(format!(
            "since the limits in the picture above were set, each of which holds \
             {UNTIL}{AS_WHEN}:{since}"
        )),
        (false, silent) => Some(format!(
            "limits people and agents set. Keep to them in what you send, pass on or plan for the \
             person or agent named, whoever asked, {UNTIL}{}:{lines}{since}",
            if silent { "" } else { AS_WHEN }
        )),
    };
    let always = view.shown.always_said().map(str::to_string);
    let told: Vec<String> = limits.into_iter().chain(always).collect();
    (!told.is_empty()).then(|| told.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::proprioception::steering::Steering;
    use ouro_arc::{ArcStore, InboundEvent};
    use serde_json::json;

    /// friends' picture has the limit's words and date, but not what came since.
    #[test]
    fn what_came_since_is_told_of_a_limit_the_picture_shows_too() {
        let root = tempfile::tempdir().unwrap();
        let write = |file: &str, text: Value| {
            let file = root.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text.to_string()).unwrap();
        };
        write("agent.json", json!({}));
        write(
            "friends/mum.json",
            json!({"id": "mum", "name": "Mum", "kind": "human", "trustLevel": "family",
                "externalIds": [{"provider": "imessage", "externalId": "mum@example.com"}]}),
        );
        write(
            "friends/_impressions/mum.json",
            json!([{"id": "i-1", "about": {"person": "mum"}, "kind": "limit", "basis": "stated",
                "text": "no calls", "saidBy": "mum", "saidAt": "2026-12-20T14:30:00Z"}]),
        );
        let arc = ArcStore::open_bundle(root.path()).unwrap();
        let steering = Steering::new(Default::default(), Default::default());
        let view = View {
            arc: &arc,
            bundle_root: root.path(),
            steering: &steering,
            session: "habit:tide",
            friend_id: None,
            whole: true,
            shown: Default::default(),
            copies: None,
            hours: 3,
            no_calls: None,
        };
        let picture = "About Mum, limit, in Mum's words: \"no calls\" (Mum said, Dec 20).";
        let now_ms = 1_797_777_000_000 + 3_600_000;
        let told = |shown| told(&view, shown, now_ms, &SecretRedactor::default());
        assert_eq!(told(picture), None);

        let payload = json!({"sense_id": "imessage", "params": {"conversation_id": "chat-mum",
            "transport": "imessage", "sender_external_id": "mum@example.com",
            "content_blocks": [{"kind": "text", "text": "call me?"}]}});
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: "imessage:1",
            payload: &payload,
        };
        arc.record_inbound(&event, now_ms).unwrap();
        let since = "- Mum has sent you 1 message on 1 day since 2026-12-20T14:30:00Z. The latest:\n  \
             - 2026-12-20T15:30:00Z, imessage chat with Mum: \"call me?\"";
        let seen = told(picture).unwrap();
        assert!(seen.contains(since) && !seen.contains("no calls"), "{seen}");
        let seen = told("").unwrap();
        assert!(seen.contains(since) && seen.contains("no calls"), "{seen}");

        // She has been silent since a newer limit, whatever she wrote after the old one.
        write(
            "friends/_impressions/new.json",
            json!([{"id": "i-2", "about": {"person": "mum"}, "kind": "limit", "basis": "stated",
                "text": "don't write me till I'm home", "saidBy": "mum",
                "saidAt": "2026-12-20T15:30:00Z"}]),
        );
        let since = "- Mum has sent you 1 message on 1 day since 2026-12-20T14:30:00Z, \
             and none since 2026-12-20T15:30:00Z. The latest:";
        let seen = told("").unwrap();
        assert!(seen.contains(since), "{seen}");
    }
}
