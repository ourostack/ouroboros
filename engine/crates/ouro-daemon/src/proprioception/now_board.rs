//! Reads the "now" board ([`ouro_mind::now`]) every turn carries: the other sessions' turns in
//! flight, what they said and decided lately, and the promises coming due.
//!
//! Everything comes from what turns and sends already write (`turn_attempts`,
//! `side_effect_journal`, the promise records) and the daemon's live list of running turns, so a
//! send is on every other session's board the moment it is delivered: no reflection or copying
//! has to happen first. A turn reads the board when it starts and the news before each later
//! step, so two sessions running at once see each other's words without either one waiting. What
//! a session already read is in its history, so it is not shown again, except the last thing each
//! chat was sent. The current session's own chat and sends are left off: its history holds them.

use crate::heart::obligations::{DUE_SOON_MS, PROMISE_KINDS, due_ms};
use crate::local_time;
use crate::proprioception::steering::Steering;
use ouro_arc::{
    ArcStore, Mark, MomentKind, Span, day_from_ms, lifecycle_open, record_due_ms, record_time_ms,
};
use ouro_core::Trust;
use ouro_mind::now::{Due, Earlier, Held, NowBoard, Rested, Sent, Working};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// How far back a running turn's message is looked for.
const RUNNING_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;

/// One session's view of the agent's other sessions.
pub(crate) struct View<'a> {
    pub arc: &'a ArcStore,
    pub bundle_root: &'a Path,
    pub steering: &'a Steering,
    /// The session looking.
    pub session: &'a str,
    /// Whom its turn answers; their own promises are already in its turn context.
    pub friend_id: Option<&'a str>,
    pub trust: Trust,
    /// How far back to read (`context.nowBoardHours`).
    pub hours: u64,
}

impl View<'_> {
    /// The board a turn starts with.
    pub(crate) fn board(&self, now_ms: u64) -> NowBoard {
        let Self {
            arc,
            bundle_root,
            friend_id,
            ..
        } = *self;
        let labels = Labels::new(arc, bundle_root);
        let running = arc
            .running_inbound(now_ms.saturating_sub(RUNNING_WINDOW_MS))
            .unwrap_or_default();
        let mut senders: Vec<(String, Option<String>)> = Vec::new();
        let working = self
            .steering
            .active(None)
            .into_iter()
            .filter(|t| t.session_id != self.session)
            .map(|t| {
                let asked = running.iter().find(|r| {
                    session_of(&r.transport, &r.payload).as_deref() == Some(&t.session_id)
                });
                let ext = asked
                    .and_then(|r| r.payload["params"]["sender_external_id"].as_str())
                    .map(str::to_string);
                senders.push((t.transport.clone(), ext.clone()));
                Working {
                    chat: labels.session(&t.session_id),
                    who: ext.and_then(|ext| labels.person(&t.transport, &ext)),
                    what: asked.and_then(|r| asked_text(&r.payload)),
                    running_ms: now_ms.saturating_sub(t.started_ms),
                    session: t.session_id,
                }
            })
            .collect();
        let (said, sent_sessions) = self.said(now_ms, true);
        NowBoard {
            working,
            due: due_promises(arc, friend_id, now_ms),
            held: held(arc, bundle_root, now_ms),
            people: people_times(
                arc,
                bundle_root,
                &senders,
                &sent_sessions,
                friend_id,
                now_ms,
            ),
            ..said
        }
    }

    /// What the other sessions said and decided since this one last looked, for its running turn.
    pub(crate) fn news(&self, now_ms: u64) -> Option<String> {
        self.said(now_ms, false).0.render_news()
    }

    /// The turn's history is saved, so what [`Self::board`] and [`Self::news`] showed is read.
    pub(crate) fn saved(&self, now_ms: u64) {
        self.steering.saved(&self.reader(), now_ms);
    }

    /// Whose reading this is. A turn that got the gist hasn't read the words whole.
    fn reader(&self) -> String {
        let gist = if self.gist() { " (gist)" } else { "" };
        format!("{}{gist}", self.session)
    }

    fn gist(&self) -> bool {
        self.trust < Trust::Family
    }

    /// The sends and rests this session has not seen, newest first, and the sessions sent to.
    /// At a turn's `start`, each chat's last send is there even when it has been seen, and a
    /// session with nothing read yet gets each chat's newest and a count of the older ones.
    fn said(&self, now_ms: u64, start: bool) -> (NowBoard, Vec<String>) {
        let since = now_ms.saturating_sub(self.hours.saturating_mul(60 * 60 * 1000));
        let mut moments = self
            .arc
            .timeline(&Span {
                since: Some(Mark::at(since)),
                own: true,
                ..Span::default()
            })
            .unwrap_or_default();
        moments.retain(|m| {
            m.session != self.session
                && sender_of(&m.key) != Some(self.session)
                // A rest that gives no reason says nothing.
                && !(m.kind == MomentKind::Rested && ouro_core::is_silent_reply(&m.text))
        });
        let (unseen, first) = self.steering.look(&self.reader(), &moments, since, start);
        let labels = Labels::new(self.arc, self.bundle_root);
        let mut board = NowBoard {
            hours: self.hours,
            gist: self.gist(),
            ..NowBoard::default()
        };
        // Per chat: its newest moment, whether a send came by, and how many were only counted.
        let mut chats: BTreeMap<String, (String, bool, usize)> = BTreeMap::new();
        for m in moments {
            let ago_ms = now_ms.saturating_sub(m.at_ms);
            let newest = !chats.contains_key(&m.session);
            let (_, sent, counted) = chats
                .entry(m.session.clone())
                .or_insert_with(|| (m.key.clone(), false, 0));
            let new = unseen.contains(&m.key);
            let whole = new && (newest || !(start && first));
            let last_send = m.kind == MomentKind::Sent && !std::mem::replace(sent, true) && start;
            if m.kind == MomentKind::Sent && (whole || last_send) {
                board.sent.push(Sent {
                    chat: labels.session(&m.session),
                    by: labels.sender(&m.key),
                    text: m.text,
                    ago_ms,
                });
            } else if whole {
                board.rested.push(Rested {
                    chat: labels.session(&m.session),
                    reason: m.text,
                    ago_ms,
                });
            } else if new {
                *counted += 1;
            }
        }
        board.earlier = chats
            .iter()
            .filter(|(_, (_, _, counted))| *counted > 0)
            .map(|(session, (newest, _, count))| Earlier {
                chat: labels.session(session),
                session: session.clone(),
                until: newest.clone(),
                count: *count,
            })
            .collect();
        let sent_to = chats
            .into_iter()
            .filter(|(_, (_, sent, _))| *sent)
            .map(|(session, _)| session)
            .collect();
        (board, sent_to)
    }
}

/// The session a `send_message` key was sent from: `tool:send_message:<session>:<call id>:<digest>`,
/// where the session itself may hold colons.
fn sender_of(key: &str) -> Option<&str> {
    key.strip_prefix("tool:send_message:")?
        .rsplitn(3, ':')
        .nth(2)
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
    let thread = payload["params"]["thread_id"]
        .as_str()
        .filter(|_| !ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&transport));
    Some(match thread {
        Some(thread) => format!("{transport}:{conv}#{thread}"),
        None => format!("{transport}:{conv}"),
    })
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

    pub(crate) fn person(&self, transport: &str, external_id: &str) -> Option<String> {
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
        if let Some(session) = sender_of(key) {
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
