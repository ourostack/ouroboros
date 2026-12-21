//! Reads the "now" board ([`ouro_mind::now`]) every turn carries: the other sessions' turns in
//! flight, the last thing sent to each chat in the past few hours, and the promises coming due.
//!
//! Everything comes from what turns and sends already write (`turn_attempts`,
//! `side_effect_journal`, the promise records) and the daemon's live list of running turns, so a
//! send is on every other session's board the moment it is delivered: no reflection or copying
//! has to happen first. The current session is left off: its own history already holds it.

use crate::heart::obligations::{DUE_SOON_MS, PROMISE_KINDS, due_ms};
use crate::local_time;
use ouro_arc::{ArcStore, day_from_ms, lifecycle_open, record_due_ms, record_time_ms};
use ouro_mind::now::{Due, Held, NowBoard, Rested, Sent, Working};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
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
    let labels = Labels::new(arc, bundle_root);
    let running = arc
        .running_inbound(now_ms.saturating_sub(RUNNING_WINDOW_MS))
        .unwrap_or_default();
    let mut senders: Vec<(String, Option<String>)> = Vec::new();
    let working = active
        .iter()
        .filter(|t| t.session_id != current_session)
        .map(|t| {
            let asked = running
                .iter()
                .find(|r| session_of(&r.transport, &r.payload).as_deref() == Some(&t.session_id));
            let params = asked.map(|r| &r.payload["params"]);
            senders.push((
                t.transport.clone(),
                params.and_then(|p| p["sender_external_id"].as_str().map(str::to_string)),
            ));
            Working {
                session: t.session_id.clone(),
                chat: labels.session(&t.session_id),
                who: params.and_then(|p| {
                    let ext = p["sender_external_id"].as_str()?;
                    labels.person(&t.transport, ext)
                }),
                what: asked.and_then(|r| asked_text(&r.payload)),
                running_ms: now_ms.saturating_sub(t.started_ms),
            }
        })
        .collect();
    let mut sent_sessions = Vec::new();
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
            if session != current_session {
                sent_sessions.push(session.clone());
            }
            (session != current_session).then(|| Sent {
                chat: labels.session(&session),
                by: labels.sender(&s.key),
                text: s.text,
                ago_ms: now_ms.saturating_sub(s.at_ms),
            })
        })
        .collect();
    let people = people_times(
        arc,
        bundle_root,
        &senders,
        &sent_sessions,
        friend_id,
        now_ms,
    );
    NowBoard {
        working,
        sent,
        rested: arc
            .last_rests(now_ms.saturating_sub(SENT_WINDOW_MS))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.session != current_session)
            .take(ouro_mind::now::MAX_SENT)
            .map(|r| Rested {
                chat: labels.session(&r.session),
                reason: r.reason,
                ago_ms: now_ms.saturating_sub(r.at_ms),
            })
            .collect(),
        due: due_promises(arc, friend_id, now_ms),
        held: held(arc, bundle_root, now_ms),
        people,
    }
}

/// The one-shot tasks held for each person until they are up, soonest first: the turn that
/// answers them sees what is waiting, and every other turn sees what is about to go out.
fn held(arc: &ArcStore, bundle_root: &Path, now_ms: u64) -> Vec<Held> {
    let quiet_of = local_time::QuietOf::new(arc, bundle_root, None);
    let mut tasks = arc.list_scheduled_tasks().unwrap_or_default();
    tasks.sort_by_key(|t| t.next_run_ms);
    let mut out: Vec<(String, Held)> = Vec::new();
    for task in tasks.into_iter().filter(local_time::QuietOf::may_hold) {
        let waits = crate::heart::scheduler::TaskUrgency::of(arc, &task)
            .is_ok_and(|u| u != crate::heart::scheduler::TaskUrgency::Now);
        let Some((person, up)) = quiet_of.held_for(&task, waits, now_ms) else {
            continue;
        };
        match out
            .iter_mut()
            .find(|(id, h)| *id == person.id && h.up == up)
        {
            Some((_, h)) => h.titles.push(task.title),
            None => out.push((
                person.id,
                Held {
                    person: person.name,
                    titles: vec![task.title],
                    up,
                },
            )),
        }
    }
    out.into_iter().map(|(_, h)| h).collect()
}

/// Each person the board names (the sender a turn in flight answers, the other side of a 1:1
/// chat sent to), in their own time, leaving out `friend_id` and people whose zone isn't known.
fn people_times(
    arc: &ArcStore,
    bundle_root: &Path,
    working: &[(String, Option<String>)],
    sent_sessions: &[String],
    friend_id: Option<&str>,
    now_ms: u64,
) -> Vec<String> {
    let friends = BundleFriends::new(bundle_root);
    let owner = friends.owner().map(|o| o.id);
    let mut seen = Vec::new();
    let mut lines = Vec::new();
    let named = working
        .iter()
        .filter_map(|(transport, ext)| Some((transport.clone(), ext.clone()?)));
    let partners = sent_sessions.iter().filter_map(|session| {
        let (transport, conv) = session.split_once(':')?;
        match arc.chat_identity(transport, conv).ok()? {
            (None, Some(ext)) => Some((transport.to_string(), ext)),
            _ => None,
        }
    });
    for (transport, ext) in named.chain(partners) {
        let Some(f) = friends.lookup(&transport, &ext) else {
            continue;
        };
        if Some(f.id.as_str()) == friend_id || seen.contains(&f.id) {
            continue;
        }
        seen.push(f.id.clone());
        let rhythm = local_time::rhythm(bundle_root, &f.id);
        let Some(clock) =
            local_time::clock(now_ms, &rhythm, owner.as_deref() == Some(f.id.as_str()))
        else {
            continue;
        };
        let mut line = format!("{}: {}", f.name, clock.line(&format!("{}'s", f.name)));
        if let Ok(Some(at)) = local_time::last_wrote(arc, &f, None) {
            line.push_str(&format!(
                "; last wrote {}",
                local_time::ago(now_ms.saturating_sub(at))
            ));
        }
        lines.push(line);
    }
    lines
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
    friends: BundleFriends,
}

impl<'a> Labels<'a> {
    pub(crate) fn new(arc: &'a ArcStore, bundle_root: &Path) -> Self {
        Self {
            arc,
            friends: BundleFriends::new(bundle_root),
        }
    }

    fn person(&self, transport: &str, external_id: &str) -> Option<String> {
        self.friends.lookup(transport, external_id).map(|f| f.name)
    }

    /// A session as people know it: `imessage group "Book club"`, `imessage chat with Pat`, or
    /// the session id itself for sessions that are not chats (`habit:heartbeat`).
    pub(crate) fn session(&self, session: &str) -> String {
        let Some((transport, conv)) = session.split_once(':') else {
            return session.to_string();
        };
        match self.arc.chat_identity(transport, conv) {
            Ok((Some(name), _)) => format!("{transport} group \"{name}\""),
            Ok((None, Some(ext))) => match self.person(transport, &ext) {
                Some(name) => format!("{transport} chat with {name}"),
                None => session.to_string(),
            },
            _ => session.to_string(),
        }
    }

    /// Who sent a message, from the key it was sent under.
    pub(crate) fn sender(&self, key: &str) -> String {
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
