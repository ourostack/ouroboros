//! Reads the "now" board ([`ouro_mind::now`]) every turn carries: the other sessions' turns in
//! flight, the last thing sent to each chat in the past few hours, and the promises coming due.
//!
//! Everything comes from what turns and sends already write (`turn_attempts`,
//! `side_effect_journal`, the promise records) and the daemon's live list of running turns, so a
//! send is on every other session's board the moment it is delivered: no reflection or copying
//! has to happen first. The current session is left off: its own history already holds it.

use crate::obligations::{DUE_SOON_MS, PROMISE_KINDS, due_ms};
use crate::rhythm::Clocks;
use ouro_arc::{ArcStore, day_from_ms, lifecycle_open, record_due_ms, record_time_ms};
use ouro_mind::now::{Due, MAX_SENT, MAX_WORKING, NowBoard, Sent, Working};
use ouro_sense_host::friends::{
    BundleFriends, FriendDirectory, FriendRecord, StaticFriends, owner_of,
};
use ouro_sense_host::steer::ActiveTurn;
use serde_json::Value;
use std::path::Path;

/// How far back the board looks for the last send to each chat.
pub const SENT_WINDOW_MS: u64 = 3 * 60 * 60 * 1000;
/// How far back a running turn's message is looked for.
const RUNNING_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;

/// The board for a turn in `current_session` (answering `friend_id`, whose own promises its turn
/// context already shows), given the turns running now.
pub fn read_now_board(
    arc: &ArcStore,
    bundle_root: &Path,
    active: &[ActiveTurn],
    current_session: &str,
    friend_id: Option<&str>,
    now_ms: u64,
) -> NowBoard {
    let clocks = Clocks {
        root: bundle_root,
        arc: Some(arc),
        now: now_ms,
        before_key: None,
        default: None,
    };
    board_with_clocks(arc, &clocks, active, current_session, friend_id)
}

pub(crate) fn board_with_clocks(
    arc: &ArcStore,
    clocks: &Clocks<'_>,
    active: &[ActiveTurn],
    current_session: &str,
    friend_id: Option<&str>,
) -> NowBoard {
    let now_ms = clocks.now;
    let mut labels = Labels::new(arc, clocks.root);
    let running = arc
        .running_inbound(now_ms.saturating_sub(RUNNING_WINDOW_MS))
        .unwrap_or_default();
    let working = active
        .iter()
        .filter(|t| t.session_id != current_session)
        .take(MAX_WORKING)
        .map(|t| {
            let asked = running
                .iter()
                .find(|r| session_of(&r.transport, &r.payload).as_deref() == Some(&t.session_id));
            let params = asked.map(|r| &r.payload["params"]);
            Working {
                session: t.session_id.clone(),
                chat: labels.session(&t.session_id),
                who: params.and_then(|p| {
                    let ext = p["sender_external_id"].as_str()?;
                    let meta = &p["transport_meta"];
                    let tenant = meta["tenant_id"]
                        .as_str()
                        .or_else(|| meta["tenantId"].as_str());
                    labels.person(&t.transport, ext, tenant)
                }),
                what: asked.and_then(|r| asked_text(&r.payload)),
                running_ms: now_ms.saturating_sub(t.started_ms),
            }
        })
        .collect();
    let sent = arc
        .last_sends(now_ms.saturating_sub(SENT_WINDOW_MS))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| {
            let transport = if s.transport.is_empty() {
                s.key.split(':').nth(1)?.to_string()
            } else {
                s.transport
            };
            let session = format!("{transport}:{}", s.conversation_id);
            (session != current_session).then(|| Sent {
                chat: labels.session(&session),
                by: labels.sender(&s.key),
                text: s.text,
                ago_ms: now_ms.saturating_sub(s.at_ms),
            })
        })
        .take(MAX_SENT)
        .collect();
    let owner = owner_of(labels.friends.0).map(|f| f.id);
    let people = labels
        .people
        .iter()
        .filter(|p| Some(p.id.as_str()) != friend_id)
        .map(|p| clocks.board_line(p, owner.as_ref() == Some(&p.id)))
        .collect();
    NowBoard {
        working,
        sent,
        people,
        due: due_promises(arc, friend_id, now_ms),
    }
}

/// The session an inbound journal row's turn runs in.
fn session_of(transport: &str, payload: &Value) -> Option<String> {
    if let Some(session) = payload["session"].as_str() {
        return Some(session.to_string());
    }
    let conv = payload["params"]["conversation_id"].as_str()?;
    let transport = payload["params"]["transport"].as_str().unwrap_or(transport);
    Some(format!("{transport}:{conv}"))
}

/// What a running turn was asked: the message's text, or its prompt's first line.
fn asked_text(payload: &Value) -> Option<String> {
    let blocks = payload["params"]["content_blocks"].as_array();
    let text = match blocks {
        Some(blocks) => blocks
            .iter()
            .filter(|b| b["kind"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        None => payload["message"]
            .as_str()?
            .lines()
            .find(|l| !l.trim().is_empty())?
            .to_string(),
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Names sessions, people and senders as people know them.
pub(crate) struct Labels<'a> {
    arc: &'a ArcStore,
    friends: StaticFriends,
    people: Vec<FriendRecord>,
}

impl<'a> Labels<'a> {
    pub(crate) fn new(arc: &'a ArcStore, bundle_root: &Path) -> Self {
        Self {
            arc,
            friends: StaticFriends(BundleFriends::new(bundle_root).records()),
            people: Vec::new(),
        }
    }

    fn person(
        &mut self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<String> {
        let friend = self
            .friends
            .lookup_in_tenant(transport, external_id, tenant)?;
        let name = friend.name.clone();
        if !self.people.iter().any(|p| p.id == friend.id) {
            self.people.push(friend);
        }
        Some(name)
    }

    /// A session as people know it: `imessage group "Book club"`, `imessage chat with Pat`, or
    /// the session id itself for sessions that are not chats (`habit:heartbeat`).
    pub(crate) fn session(&mut self, session: &str) -> String {
        let Some((transport, conv)) = session.split_once(':') else {
            return session.to_string();
        };
        match self.arc.chat_identity(transport, conv) {
            Ok((Some(name), _)) => format!("{transport} group \"{name}\""),
            Ok((None, Some(ext))) => match self.person(transport, &ext, None) {
                Some(name) => format!("{transport} chat with {name}"),
                None => session.to_string(),
            },
            _ => session.to_string(),
        }
    }

    /// Who sent a message, from the key it was sent under.
    pub(crate) fn sender(&mut self, key: &str) -> String {
        if let Some(rest) = key.strip_prefix("tool:send_message:") {
            // `<session>:<call id>:<digest>`; the session itself may hold colons.
            let session = rest.rsplitn(3, ':').nth(2).unwrap_or(rest);
            return format!("{} via send_message", self.session(session));
        }
        match key.split(':').next() {
            Some("out") => "that chat's own turn".into(),
            Some("notice") => "a harness notice".into(),
            Some(other) => other.to_string(),
            None => key.to_string(),
        }
    }
}

/// Open promises due within [`DUE_SOON_MS`], soonest first, leaving out `friend_id`'s own.
fn due_promises(arc: &ArcStore, friend_id: Option<&str>, now_ms: u64) -> Vec<Due> {
    let mut due: Vec<(u64, Due)> = PROMISE_KINDS
        .iter()
        .flat_map(|kind| {
            arc.list(kind)
                .unwrap_or_default()
                .into_iter()
                .map(move |r| (*kind, r))
        })
        .filter(|(kind, r)| lifecycle_open(kind, &r.body) == Some(true))
        .filter(|(_, r)| friend_id.is_none_or(|f| r.body["origin"]["friendId"].as_str() != Some(f)))
        .filter_map(|(_, r)| {
            let at = due_ms(record_due_ms(&r.body), record_time_ms(&r.body))?;
            (at <= now_ms.saturating_add(DUE_SOON_MS)).then(|| {
                let title = ["content", "title", "summary"]
                    .iter()
                    .find_map(|k| r.body[*k].as_str())
                    .unwrap_or(&r.id)
                    .to_string();
                (
                    at,
                    Due {
                        id: r.id,
                        title,
                        day: day_from_ms(at),
                        overdue: at < now_ms,
                    },
                )
            })
        })
        .collect();
    due.sort_by_key(|(at, _)| *at);
    due.into_iter().map(|(_, d)| d).collect()
}
