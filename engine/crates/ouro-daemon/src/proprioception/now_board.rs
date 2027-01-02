//! Reads the "now" board ([`ouro_mind::now`]) every turn carries: the other sessions' turns in
//! flight, what they said and decided lately, and the open cards nobody is on.
//!
//! Everything comes from what turns and sends already write (`turn_attempts`,
//! `side_effect_journal`) and the daemon's live list of running turns, so a send is on every other session's board the moment it is delivered: no reflection or copying
//! has to happen first. A turn reads the board when it starts and the news before each later
//! step, so two sessions running at once see each other's words without either one waiting. What
//! a session already read is in its history, so it is not shown again, except the last thing each
//! chat was sent. The current session's own chat and sends are left off: its history holds them.
//!
//! The agent's other machines tell theirs in their notes ([`Lately`]), so they are on the board
//! too, each with its machine and how old the news is. Nothing here waits for one of them.

use crate::hands::outbound_record::{is_unconfirmed, note_read};
use crate::heart::copies::{Copies, There, from_abroad, same_chat, same_session};
use crate::heart::hand_off;
use crate::heart::keep_checking::is_check;
use crate::heart::monitors;
use crate::local_time;
use crate::nerves::friction::{Backlog, accepted_by, offer_id, severity_rank};
use crate::proprioception::card_words::CardDesks;
use crate::proprioception::peer_board::is_agent;
use crate::proprioception::related::{Desk, OpenCards, about};
use crate::proprioception::shown::Shown;
use crate::proprioception::steering::Steering;
use ouro_arc::{
    ArcStore, JobMonitor, KIND_JOB_MONITORS, Mark, Moment, MomentKind, RunningInbound,
    ScheduledTask, Span, TASK_PAUSED, TASK_WATCHING,
};
use ouro_core::{Message, Role, Trust};
use ouro_mind::now::{
    Elsewhere, FamilyAsk, Named, NowBoard, Problems, Rested, RestedThere, Sent, Silence, Since,
    Working, gist,
};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::steer::ActiveTurn;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// How far back a running turn's message is looked for.
const RUNNING_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;

/// How many sessions a refusal lists.
const CLOSEST: usize = 5;

/// One session's view of the agent's other sessions.
pub(crate) struct View<'a> {
    pub arc: &'a ArcStore,
    pub bundle_root: &'a Path,
    pub steering: &'a Steering,
    /// The session looking.
    pub session: &'a str,
    /// Whom its turn answers. A restricted group's board cannot use the sender as its sole reader.
    pub friend_id: Option<&'a str>,
    /// Everyone who reads this session is Family, so other chats' words may show whole. They stay
    /// in its history, where anyone who writes in the chat can get at them.
    pub whole: bool,
    /// What of it is kept from somebody who reads here.
    pub shown: Shown,
    /// The agent's copies on other machines.
    pub copies: Option<&'a Copies>,
    /// How far back to read (`context.nowBoardHours`).
    pub hours: u64,
    /// When the voice sense said it was on no call: one that sent its last message before then is
    /// over. `None` when it is on one or hasn't said, as which are over isn't known.
    pub no_calls: Option<u64>,
}

pub(crate) fn no_calls(host: &Mutex<Option<Host>>) -> Option<u64> {
    let host = host.lock().unwrap_or_else(PoisonError::into_inner).clone();
    host?.none_live_at("voice")
}

/// What this machine's sessions are doing and said lately, as its note tells the other machines.
/// Only each chat's newest message has words, cut to a gist, so a note stays small.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Lately {
    running: Vec<Running>,
    chats: Vec<Spoke>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Running {
    chat: Named,
    who: Option<String>,
    what: Option<String>,
    started_ms: u64,
}

/// What was said to one chat, and when its session ended a turn without a word.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Spoke {
    chat: Named,
    newest: Option<Said>,
    /// The sends before it, by journal key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rested: Vec<u64>,
    /// As [`NowBoard::turned_away`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    turned_away: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Said {
    key: String,
    by: Named,
    text: String,
    at_ms: u64,
    /// It was said in a phone call that has ended.
    #[serde(default)]
    over: bool,
    /// Its service hasn't said that it arrived.
    #[serde(default)]
    unsure: bool,
}

impl Lately {
    pub(crate) fn of(daemon: &crate::Daemon) -> Self {
        let Ok(arc) = daemon.arc_store() else {
            return Self::default();
        };
        let bundle = daemon.bundle();
        let labels = Labels::new(&arc, bundle.root());
        let now_ms = daemon.clock.now_ms();
        let running = arc.running_inbound(now_ms.saturating_sub(RUNNING_WINDOW_MS));
        let running = running.unwrap_or_default();
        let gist = |text: &str| gist(&ouro_core::redact::hide_link_keys(text));
        let active = daemon.steering.active(None);
        let running = active.iter().map(|t| {
            let (ext, what) = answering(t, &running);
            Running {
                chat: labels.session(&t.session_id),
                who: ext.and_then(|ext| labels.person(&t.transport, &ext)),
                what: what.map(|what| gist(&what)),
                started_ms: t.started_ms,
            }
        });
        let mut lately = Self {
            running: running.collect(),
            chats: Vec::new(),
        };
        let since = window(now_ms, bundle.agent.context.now_board_hours);
        let no_calls = no_calls(&daemon.sense_host);
        let mut places = HashMap::new();
        for m in said_since(&arc, since) {
            if silent(&m) {
                continue;
            }
            let place = *places.entry(m.session.clone()).or_insert_with(|| {
                lately.chats.push(Spoke {
                    chat: labels.session(&m.session),
                    newest: None,
                    earlier: Vec::new(),
                    rested: Vec::new(),
                    turned_away: Vec::new(),
                });
                lately.chats.len() - 1
            });
            let chat = &mut lately.chats[place];
            if m.kind != MomentKind::Sent {
                match from_stranger(&m.key) {
                    true => chat.turned_away.push(m.at_ms),
                    false => chat.rested.push(m.at_ms),
                }
            } else if chat.newest.is_some() {
                chat.earlier.push((m.key, m.at_ms));
            } else {
                chat.newest = Some(Said {
                    by: labels.sender(&m.key, &m.session),
                    text: gist(&m.text),
                    at_ms: m.at_ms,
                    over: ended(&m, no_calls),
                    unsure: matches!(arc.get_side_effect(&m.key), Ok(Some(row))
                        if row.receipt.as_ref().is_some_and(is_unconfirmed)),
                    key: m.key,
                });
            }
        }
        lately
    }
}

impl Lately {
    /// Leaves out what comes from a chat that `may` not be shown.
    pub(crate) fn keep(&mut self, may: impl Fn(&str) -> bool) {
        self.running.retain(|r| may(&r.chat.id));
        self.chats
            .retain(|c| may(&c.chat.id) && c.newest.iter().all(|said| may(&said.by.id)));
    }
}

/// What the agent said and decided in any session since `since`, newest first.
fn said_since(arc: &ArcStore, since: u64) -> Vec<Moment> {
    let span = Span {
        since: Some(Mark::at(since)),
        own: true,
        ..Span::default()
    };
    arc.timeline(&span).unwrap_or_default()
}

/// Where a board that reads `hours` back begins.
fn window(now_ms: u64, hours: u64) -> u64 {
    now_ms.saturating_sub(hours.saturating_mul(60 * 60 * 1000))
}

/// A stranger's message is kept as a rest that says who wrote (`hold_stranger`).
fn from_stranger(key: &str) -> bool {
    key.starts_with("stranger:")
}

/// A rest without a reason.
fn silent(m: &Moment) -> bool {
    m.kind == MomentKind::Rested && ouro_core::is_silent_reply(&m.text)
}

/// Whether `m` was said in a phone call that is over ([`View::no_calls`]).
fn ended(m: &Moment, no_calls: Option<u64>) -> bool {
    m.session.starts_with("voice_pstn:") && no_calls > Some(m.at_ms)
}

/// Who wrote the message turn `t` answers, by their id on its transport, and what it says.
fn answering(t: &ActiveTurn, running: &[RunningInbound]) -> (Option<String>, Option<String>) {
    let asked = running.iter().find(|r| {
        session_of(&r.transport, &r.payload).as_deref() == Some(&t.session_id)
            && !ouro_sense_host::relay::is_relay(&r.payload["params"]["transport_meta"])
    });
    let ext = asked.and_then(|r| r.payload["params"]["sender_external_id"].as_str());
    (
        ext.map(str::to_string),
        asked.and_then(|r| asked_text(&r.payload)),
    )
}

/// Another machine and its turns when it was last heard, before what it said.
fn elsewhere(there: &There, now_ms: u64) -> Elsewhere {
    let running = there.lately.running.iter();
    Elsewhere {
        on: there.name.clone(),
        heard_ago_ms: now_ms.saturating_sub(there.heard_ms),
        silence: match (there.stopped, there.alive) {
            (true, _) => Some(Silence::Stopped),
            (_, false) => Some(Silence::Quiet),
            _ => None,
        },
        working: running
            .map(|r| Working {
                chat: r.chat.clone(),
                who: r.who.clone(),
                what: r.what.clone(),
                running_ms: now_ms.saturating_sub(r.started_ms),
            })
            .collect(),
        ..Elsewhere::default()
    }
}

/// All that another machine last told of its sessions, for `peek_session`.
pub(crate) fn told_by(there: &There) -> Value {
    let at = crate::format_utc_iso8601;
    let Lately { running, chats } = &there.lately;
    let running = running.iter().map(|r| {
        json!({"session": r.chat.id, "chat": r.chat.name, "from": r.who, "received": r.what,
            "started": at(r.started_ms)})
    });
    let mut chats: Vec<&Spoke> = chats.iter().collect();
    let newest = |c: &&Spoke| {
        let quiet = c.rested.iter().chain(&c.turned_away);
        quiet.copied().chain(c.newest.iter().map(|s| s.at_ms)).max()
    };
    chats.sort_by_key(|c| std::cmp::Reverse(newest(c)));
    let chats = chats.into_iter().map(|c| {
        let mut chat = json!({"session": c.chat.id, "chat": c.chat.name});
        if let Some(said) = &c.newest {
            chat["sent"] = json!({"at": at(said.at_ms), "by": said.by.to_string(),
                "text": said.text, "earlier": c.earlier.len()});
            if said.over {
                chat["call_is_over"] = json!(true);
            }
            if said.unsure {
                chat["sent"]["unconfirmed"] = json!(true);
            }
        }
        for (key, times) in [
            ("rested", &c.rested),
            ("wrote_and_got_no_turn", &c.turned_away),
        ] {
            if !times.is_empty() {
                chat[key] = times.iter().map(|ms| at(*ms)).collect();
            }
        }
        chat
    });
    let state = match (there.stopped, there.alive) {
        (true, _) => "stopped",
        (_, false) => "quiet, so this may be over",
        _ => "up",
    };
    json!({"on": there.name, "heard": at(there.heard_ms), "state": state,
        "running": running.collect::<Vec<_>>(), "chats": chats.collect::<Vec<_>>()})
}

/// A moment on the machine `on`, as a session here keeps in mind that it has read it.
fn moment_on(on: &There, kind: MomentKind, key: &str, chat: &Named, at_ms: u64) -> Moment {
    Moment {
        kind,
        key: format!("{key} on {}", on.machine),
        message_id: None,
        session: chat.id.clone(),
        sender: None,
        text: String::new(),
        at_ms,
    }
}

/// A watch's words, after the name of the other machine it runs on.
fn place(on: &str, what: &str) -> String {
    if on.is_empty() {
        return what.into();
    }
    format!("on {on}: {what}")
}

impl View<'_> {
    /// The sense may have normalized away an unreadable iMessage address. Check the
    /// opening event, not today's chat membership, before showing the board or limits.
    pub(crate) fn for_board(mut self, req: &crate::TurnRequest) -> Self {
        if let Some(group) = &req.group {
            if self.whole
                && (req.transport.as_deref() == Some("imessage")
                    || self.session.starts_with("imessage:"))
            {
                self.whole = self.complete_roster(req.inbound_key.as_deref(), group);
            }
            if !self.whole {
                self.friend_id = None;
            }
        }
        self
    }

    /// A Family sender in a restricted group may see what was said there, but not a
    /// previous Family turn's private context. The sender's authority stays the same.
    pub(crate) fn history_trust(&self, sender: Trust) -> Trust {
        if !self.whole && sender == Trust::Family {
            Trust::Friend
        } else {
            sender
        }
    }

    fn complete_roster(&self, key: Option<&str>, group: &GroupChat) -> bool {
        let Some(key) = key else { return false };
        let sql = "SELECT json_extract(payload, '$.params.transport_meta') FROM inbound_journal \
            WHERE idempotency_key = ?1 AND transport = 'imessage' \
            AND 'imessage:' || json_extract(payload, '$.params.conversation_id') = ?2";
        let Ok(Some(meta)) = self.arc.find_payload(sql, &[key, self.session]) else {
            return false;
        };
        let Some(handles) = meta["participants"].as_array() else {
            return false;
        };
        meta["is_group"] == true
            && !handles.is_empty()
            && meta["participant_count"].as_u64() == Some(handles.len() as u64)
            && handles
                .iter()
                .map(Value::as_str)
                .eq(group.participants.iter().map(|p| Some(p.handle.as_str())))
    }

    /// The board a turn starts with.
    pub(crate) fn board(&self, now_ms: u64, desk: Option<&Desk>) -> NowBoard {
        let Self {
            arc,
            bundle_root,
            friend_id,
            ..
        } = *self;
        let labels = Labels::new(arc, bundle_root);
        let running = arc.running_inbound(now_ms.saturating_sub(RUNNING_WINDOW_MS));
        let active = self.steering.active(None);
        let mut senders: Vec<(String, Option<String>)> = Vec::new();
        let working = active
            .iter()
            .filter(|t| t.session_id != self.session && self.shown.session(arc, &t.session_id))
            .map(|t| {
                let (ext, what) = answering(t, running.as_deref().unwrap_or_default());
                senders.push((t.transport.clone(), ext.clone()));
                Working {
                    chat: labels.session(&t.session_id),
                    who: ext.and_then(|ext| labels.person(&t.transport, &ext)),
                    what,
                    running_ms: now_ms.saturating_sub(t.started_ms),
                }
            })
            .collect();
        let said = self.said(now_ms, true);
        let sent_sessions: Vec<String> = said.sent.iter().map(|s| s.chat.id.clone()).collect();
        let mut board = NowBoard {
            working,
            waiting: self.waiting(&labels, now_ms),
            people: people_times(
                arc,
                bundle_root,
                &senders,
                &sent_sessions,
                friend_id,
                now_ms,
            ),
            ..said
        };
        if self.whole {
            match crate::heart::family_reviews::pending(arc, now_ms, &active) {
                Ok(pending) => {
                    let own = self.session.strip_prefix("scheduled:");
                    board.family_requests = pending
                        .into_iter()
                        .filter(|r| own != Some(ouro_arc::family_review_task(&r.id).as_str()))
                        .map(|r| FamilyAsk {
                            ago_ms: now_ms.saturating_sub(r.at_ms),
                            id: r.id,
                            waiting: r.waiting,
                            owner_asked: r.owner_asked,
                            turn: r.turn,
                        })
                        .collect();
                }
                Err(_) => board.family_requests_unknown = true,
            }
            board.problems = self.problems();
            board.unheard = crate::heart::hand_off::unheard(arc)
                .into_iter()
                .filter(|job| self.shown.session(arc, &job.asker))
                .map(|job| ouro_mind::now::Unheard {
                    chat: labels.session(&job.asker),
                    ago_ms: now_ms.saturating_sub(job.since_ms),
                    id: job.id,
                    wake: job.wake,
                    asks: job.asks,
                    stopped: job.stopped,
                    refused: job.refused,
                })
                .collect();
            let cards;
            let open = match desk {
                Some(desk) => &desk.open,
                None => {
                    cards = OpenCards::read(bundle_root, |_, _, _| {}).0;
                    &cards
                }
            };
            board.cards_unknown = open.partial;
            board.remote_unknown = self.copies.is_some_and(|copies| !copies.observing());
            let work = running
                .and_then(|rows| self.idle(&mut board, open, &active, &rows, now_ms, |_| false));
            board.work_unknown = work.is_err();
            board.idle = work.map_or(0, |idle| idle.len());
        }
        board
    }

    fn problems(&self) -> Problems {
        let mut backlog = Backlog::scan(self.bundle_root);
        let mut problems = Problems {
            partial: backlog.partial,
            ..Problems::default()
        };
        let machine = self.arc.machine();
        // Keep the backlog's oldest-first order within a severity.
        backlog
            .open
            .sort_by_key(|e| std::cmp::Reverse(e["severity"].as_str().and_then(severity_rank)));
        for entry in backlog.open {
            let Some(id) = offer_id(&entry) else {
                problems.local_only += 1;
                continue;
            };
            if machine.is_none() || entry["offer"]["machine"].as_str() != machine.as_deref() {
                problems.elsewhere += 1;
                continue;
            }
            let list = match accepted_by(&entry) {
                Some(owner) if owner == self.session => &mut problems.mine,
                Some(_) => continue,
                None if entry["offer"]["issue_url"].is_string()
                    || entry["same_fault_as"].is_string() =>
                {
                    &mut problems.filed
                }
                None => &mut problems.unclaimed,
            };
            let title = entry["offer"]["title"]
                .as_str()
                .unwrap_or("Reported problem");
            let severity = entry["severity"]
                .as_str()
                .filter(|s| severity_rank(s).is_some());
            let refused =
                entry["offer"]["issue_url"].is_null() && entry["offer"]["filing"].is_object();
            list.push(Named {
                id: id.into(),
                name: Some(format!(
                    "{title} ({}{})",
                    severity.unwrap_or("unknown severity"),
                    if refused { ", not filed yet" } else { "" }
                )),
            });
        }
        problems
    }

    /// The notes waiting in people's chats, where only Family reads. An agent's chat has none here:
    /// what waits there is not news a person is owed.
    fn waiting(&self, labels: &Labels<'_>, now_ms: u64) -> Vec<ouro_mind::now::Waiting> {
        if !self.whole {
            return Vec::new();
        }
        let mut chats: BTreeMap<String, Vec<Moment>> = BTreeMap::new();
        for steer in self.arc.steers().unwrap_or_default() {
            chats.entry(steer.session.clone()).or_default().push(steer);
        }
        chats.retain(|chat, _| {
            let may = chat != self.session && self.shown.session(self.arc, chat);
            may && labels.with_people(chat)
        });
        let mut waiting = Vec::new();
        for (chat, notes) in chats {
            // Newest first, and a chat reads all it has at once, so the rest were read too.
            let unread = notes.iter().take_while(|note| {
                let from = labels.sender(&note.key, &chat).id;
                note_read(self.bundle_root, self.arc, &from, note) == Ok(false)
            });
            let unread: Vec<&Moment> = unread.collect();
            if let Some(oldest) = unread.last() {
                waiting.push(ouro_mind::now::Waiting {
                    chat: labels.session(&chat),
                    count: unread.len(),
                    oldest_ms: now_ms.saturating_sub(oldest.at_ms),
                    oldest: oldest.key.clone(),
                });
            }
        }
        waiting
    }

    /// A malformed row must not silently disappear and make a card look idle.
    fn watches(&self) -> ouro_arc::Result<HashMap<String, JobMonitor>> {
        let mut watches = HashMap::new();
        for r in self.arc.list(KIND_JOB_MONITORS)? {
            watches.insert(r.id, serde_json::from_value::<JobMonitor>(r.body)?);
        }
        Ok(watches)
    }

    /// Whether this machine keeps the watch `m` of task `t`, and it isn't over.
    fn keeps(&self, t: &ScheduledTask, m: &JobMonitor) -> bool {
        !m.done && monitors::kept_by(self.arc, t, m).is_none()
    }

    fn is_live(
        &self,
        t: &ScheduledTask,
        watch: Option<&JobMonitor>,
        paused: bool,
        now_ms: u64,
    ) -> bool {
        let over = |m: &JobMonitor| {
            !self.keeps(t, m) || monitors::deadline(m).is_some_and(|at| now_ms >= at)
        };
        monitors::live_on_board(t, watch, paused) && !watch.is_some_and(over)
    }

    /// The id and the words of each task, watch and handed-off job that is live here. A card's
    /// regular check counts only while it runs. What only another machine can run or end, and came
    /// here with its database, counts only as that machine tells.
    pub(crate) fn live_work(&self, now_ms: u64) -> ouro_arc::Result<Vec<(String, String)>> {
        let watches = self.watches()?;
        let paused = self.arc.flag(crate::PAUSE_CONTROL_FLAG)?;
        let mut tasks = self.arc.list_scheduled_tasks()?;
        let elsewhere = self.arc.elsewhere();
        let theirs = |t: &ScheduledTask| elsewhere(t.machine_id.as_deref());
        let others: Vec<_> = tasks.iter().filter(|t| theirs(t)).cloned().collect();
        let owned = hand_off::owned(self.arc, &others)?;
        tasks.retain(|t| {
            let stays = || owned.contains(&t.id) || hand_off::keeps_record(self.arc, &t.id);
            self.is_live(t, watches.get(&t.id), paused, now_ms)
                && !is_check_between_runs(t)
                && !(theirs(t) && (hand_off::is_job(&t.id) || stays()))
        });
        let words = |t: ScheduledTask| {
            let words = monitors::words(&t, watches.get(&t.id));
            (t.id, words)
        };
        Ok(tasks.into_iter().map(words).collect())
    }

    /// The open cards with nothing live on them, by what a turn, a task or a watch leaves in the
    /// store anyway. A task or watch counts for each card it names, and for the card of a session
    /// it names or was started by. A habit runs whatever happens, so it counts for none. Of the agent's other
    /// machines it knows only the watches. Tasks that are `besides` count for none either.
    fn idle(
        &self,
        board: &mut NowBoard,
        open: &OpenCards,
        active: &[ActiveTurn],
        running: &[RunningInbound],
        now_ms: u64,
        besides: impl Fn(&ScheduledTask) -> bool,
    ) -> ouro_arc::Result<BTreeSet<String>> {
        let mut tasks: Vec<_> = self
            .arc
            .scheduled_tasks()
            .list::<ScheduledTask>()?
            .into_iter()
            .map(|r| r.body)
            .collect();
        // The board is for a session that may not be the one they came from.
        for t in &mut tasks {
            t.title = ouro_core::redact::hide_link_keys(&t.title);
            t.prompt = ouro_core::redact::hide_link_keys(&t.prompt);
        }
        let paused = self.arc.flag(crate::PAUSE_CONTROL_FLAG)?;
        let mut there = self.copies.map(Copies::watching).unwrap_or_default();
        there.retain(|(on, w)| {
            if w.paused {
                board
                    .paused_watches
                    .push((w.id.clone(), place(on, &w.what)));
            }
            !w.paused && !w.held && w.expires_at_ms.is_none_or(|at| now_ms < at)
        });
        if open.ids.is_empty() && !tasks.iter().any(|t| t.status == TASK_PAUSED) {
            return Ok(BTreeSet::new());
        }
        let watches = self.watches()?;
        tasks.retain(|t| {
            let ours = |m: &JobMonitor| self.keeps(t, m);
            let watch = watches.get(&t.id);
            if t.status == TASK_PAUSED && watch.is_some_and(ours) && self.shown.task(self.arc, t) {
                board.paused_watches.push((t.id.clone(), t.prompt.clone()));
            }
            self.is_live(t, watch, paused, now_ms) && !besides(t)
        });
        if open.ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let live: Vec<(&ScheduledTask, String)> = tasks
            .iter()
            .map(|t| (t, monitors::words(t, watches.get(&t.id))))
            .collect();
        let sessions = self.sessions(open, active, running, &live)?;
        let desks = CardDesks::read(self.bundle_root);
        for (_, watch) in &mut there {
            // Its machine may lack the card, or be on a build that misses some names.
            let named = desks.named(&watch.words(), &open.known);
            let live = named.iter().filter(|id| open.ids.contains(*id));
            watch.cards.extend(live.cloned());
        }
        let named: Vec<_> = live
            .iter()
            .map(|(_, words)| desks.named(words, &open.known))
            .collect();
        let busy = |id: &String| {
            let mut on = sessions.iter().filter(|s| s.on.contains(&id));
            named.iter().any(|cards| cards.contains(id))
                || there.iter().any(|(_, w)| w.cards.contains(id))
                || on.any(|s| s.running || live.iter().any(|(_, words)| names(words, &s.id)))
        };
        Ok(open.ids.iter().filter(|id| !busy(id)).cloned().collect())
    }

    /// The open cards that something live is on, or a chat whose turn is running or waits for a yes.
    /// A card's regular check counts only while it runs.
    pub(crate) fn busy_cards(&self, now_ms: u64) -> ouro_arc::Result<BTreeSet<String>> {
        let since = now_ms.saturating_sub(RUNNING_WINDOW_MS);
        let running = self.arc.running_inbound(since)?;
        let active = self.steering.active(None);
        let mut open = OpenCards::read(self.bundle_root, |_, _, _| {}).0;
        let board = &mut NowBoard::default();
        let idle = self.idle(
            board,
            &open,
            &active,
            &running,
            now_ms,
            is_check_between_runs,
        )?;
        let mut busy = std::mem::take(&mut open.ids);
        busy.retain(|id| !idle.contains(id));
        for turn in active.iter().filter(|t| t.session_id.contains(':')) {
            let history = self.arc.session_history_blob(&turn.session_id)?;
            if let Some(id) = history.as_deref().and_then(about) {
                busy.extend(idle.get(id).cloned());
            }
        }
        for asked in self.arc.list_approvals(Some(now_ms))? {
            let history = self.arc.session_history_blob(&asked.session_id)?;
            let history = history.unwrap_or_default();
            busy.extend(idle.iter().filter(|id| names(&history, id)).cloned());
        }
        busy.extend(self.copies.map(Copies::on_cards).unwrap_or_default());
        Ok(busy)
    }

    /// The sessions that may be on an open card: a lane's history is read only if it's running or a
    /// live task or watch names it.
    fn sessions<'a>(
        &self,
        open: &'a OpenCards,
        active: &[ActiveTurn],
        running: &[RunningInbound],
        live: &[(&ScheduledTask, String)],
    ) -> ouro_arc::Result<Vec<Session<'a>>> {
        let active = active.iter().filter(|t| !t.session_id.contains(':'));
        let mut sessions: BTreeMap<String, bool> =
            active.map(|t| (t.session_id.clone(), true)).collect();
        if !live.is_empty() {
            // Index task words once instead of rescanning every prompt for every past lane.
            let words: HashSet<_> = live
                .iter()
                .flat_map(|(_, text)| text.split(|c| !id_part(c)))
                .collect();
            for id in self.arc.named_history_ids()? {
                if words.contains(id.as_str())
                    || (!id.chars().all(id_part) && live.iter().any(|(_, text)| names(text, &id)))
                {
                    sessions.entry(id).or_insert(false);
                }
            }
        }
        sessions
            .into_iter()
            .map(|(id, is_running)| {
                let history = match self.arc.session_history_blob(&id)? {
                    Some(blob) => blob,
                    None => {
                        let path = crate::session_history_path(self.bundle_root, &id);
                        match std::fs::read_to_string(&path) {
                            Ok(text) => text,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "[]".into(),
                            Err(source) => return Err(ouro_arc::ArcError::Io { path, source }),
                        }
                    }
                };
                let said = serde_json::from_str::<Vec<Message>>(&history)?;
                // A turn's first step is not in its history yet.
                let asked = running
                    .iter()
                    .filter(|r| {
                        is_running && session_of(&r.transport, &r.payload).as_ref() == Some(&id)
                    })
                    .filter_map(|r| r.payload["message"].as_str().map(str::to_string));
                let told = said
                    .iter()
                    .filter(|m| m.role == Role::User)
                    .map(crate::spoken_text)
                    .find(|text| !text.trim().is_empty());
                let named = asked
                    .chain(told)
                    .map(|brief| {
                        open.ids
                            .iter()
                            .filter(|c| names(&brief, c))
                            .collect::<Vec<_>>()
                    })
                    .find(|cards| !cards.is_empty());
                Ok(Session {
                    on: named.unwrap_or_else(|| {
                        let found = about(&history).and_then(|id| open.ids.get(id));
                        found.into_iter().collect()
                    }),
                    running: is_running,
                    id,
                })
            })
            .collect()
    }

    /// What the other sessions sent since this one last looked, for its running turn.
    pub(crate) fn news(&self, now_ms: u64) -> Option<String> {
        let news = self.said(now_ms, false).render_news()?;
        Some(ouro_core::redact::hide_link_keys(&news))
    }

    /// The turn's history is saved, so what [`Self::board`] and [`Self::news`] showed is read.
    pub(crate) fn saved(&self, now_ms: u64) {
        self.steering.saved((self.session, self.whole), now_ms);
    }

    /// Whether the other machine's send under `key` is known here: this session had it sent there,
    /// so its history holds it, or it came with a copied database.
    fn has(&self, key: &str) -> bool {
        sender_of(key).and_then(from_abroad) == Some(self.session)
            || matches!(self.arc.get_side_effect(key), Ok(Some(_)))
    }

    /// The newest send this session has not seen to each chat, with a count of the earlier ones, and
    /// how many sessions rested, here and on each other machine. At a turn's `start`, each chat's
    /// last send is there even when it has been seen.
    fn said(&self, now_ms: u64, start: bool) -> NowBoard {
        let since = window(now_ms, self.hours);
        // Same-chat sends already live in history. Other moments have no audience proof here.
        let mut moments = if self.whole {
            said_since(self.arc, since)
        } else {
            Vec::new()
        };
        moments.retain(|m| shows(m, self.session) && self.shown.moment(self.arc, m));
        let (mut sends, mut rests): (Vec<_>, Vec<_>) = moments
            .into_iter()
            .partition(|m| m.kind == MomentKind::Sent);
        let (sends_here, rests_here) = (sends.len(), rests.len());
        // What another machine sent in this very chat is news: this history doesn't hold it.
        let mut there = match self.copies {
            Some(copies) if self.whole => copies.elsewhere(),
            _ => Vec::new(),
        };
        for there in &mut there {
            there.lately.keep(|chat| self.shown.session(self.arc, chat));
        }
        let mut said_there = Vec::new();
        for (on, there) in there.iter().enumerate() {
            for spoke in &there.lately.chats {
                let sent = |key: &str, at_ms| {
                    let news = at_ms >= since && !self.has(key);
                    news.then(|| moment_on(there, MomentKind::Sent, key, &spoke.chat, at_ms))
                };
                // A chat isn't told that it was sent what may not have arrived.
                let newest = spoke.newest.as_ref();
                let newest =
                    newest.filter(|s| !s.unsure || !same_session(&spoke.chat.id, self.session));
                if let Some((said, m)) = newest.and_then(|s| Some((s, sent(&s.key, s.at_ms)?))) {
                    let earlier = spoke.earlier.iter();
                    let earlier: Vec<Moment> =
                        earlier.filter_map(|(key, at)| sent(key, *at)).collect();
                    said_there.push((on, spoke, said, m.key.clone(), earlier.clone()));
                    sends.push(m);
                    sends.extend(earlier);
                }
                for (kind, at) in [("rest", &spoke.rested), ("stranger", &spoke.turned_away)] {
                    let at = at.iter().filter(|at| **at >= since);
                    rests.extend(at.map(|at| {
                        let key = format!("{kind}:{}:{at}", spoke.chat.id);
                        moment_on(there, MomentKind::Rested, &key, &spoke.chat, *at)
                    }));
                }
            }
        }
        let reader = (self.session, self.whole);
        let unseen = self.steering.look(reader, &sends, (since, now_ms), start);
        // told: the other machines' sends are shown from `said_there`, each with its count of earlier ones
        sends.truncate(sends_here);
        let labels = Labels::new(self.arc, self.bundle_root);
        let mut board = NowBoard {
            hours: self.hours,
            all_family: self.whole,
            session: Some(self.session.into()),
            elsewhere: there.iter().map(|t| elsewhere(t, now_ms)).collect(),
            ..NowBoard::default()
        };
        for (on, spoke, said, key, earlier) in said_there {
            if start || unseen.contains(&key) {
                let earlier = earlier.iter();
                board.elsewhere[on].sent.push(Sent {
                    chat: spoke.chat.clone(),
                    by: said.by.clone(),
                    text: said.text.clone(),
                    ago_ms: now_ms.saturating_sub(said.at_ms),
                    since: None,
                    earlier: earlier
                        .filter(|m| said.over || unseen.contains(&m.key))
                        .count(),
                    over: said.over,
                });
            }
        }
        for m in sends {
            let new = unseen.contains(&m.key);
            if let Some(newer) = board.sent.iter_mut().find(|s| s.chat.id == m.session) {
                newer.earlier += usize::from(new || newer.over);
            } else if new || start {
                board.sent.push(Sent {
                    chat: labels.session(&m.session),
                    by: labels.sender(&m.key, &m.session),
                    since: labels.since(&m, now_ms),
                    text: ouro_core::redact::hide_link_keys(&m.text),
                    ago_ms: now_ms.saturating_sub(m.at_ms),
                    earlier: 0,
                    over: ended(&m, self.no_calls),
                });
            }
        }
        // News of rests alone isn't shown, so they stay unread for the next look to count.
        let sent_there = board.elsewhere.iter().any(|e| !e.sent.is_empty());
        if start || sent_there || !board.sent.is_empty() {
            let unseen = self.steering.look(reader, &rests, (since, now_ms), false);
            let rested_there = rests.split_off(rests_here);
            let count = |stranger| {
                let mut rests = rests
                    .iter()
                    .filter(|m| unseen.contains(&m.key) && from_stranger(&m.key) == stranger);
                let sessions: HashSet<&str> = rests.clone().map(|m| m.session.as_str()).collect();
                Some(Rested {
                    since: rests.next_back()?.key.clone(),
                    sessions: sessions.len(),
                })
            };
            board.rested = count(false);
            board.turned_away = count(true);
            for (at, on) in there.iter().zip(&mut board.elsewhere) {
                let on_it = format!(" on {}", at.machine);
                let count = |stranger| {
                    let rests = rested_there.iter().filter(|m| {
                        unseen.contains(&m.key)
                            && m.key.ends_with(&on_it)
                            && from_stranger(&m.key) == stranger
                    });
                    let last = rests.clone().max_by_key(|m| m.at_ms)?;
                    let sessions: HashSet<&str> = rests.map(|m| m.session.as_str()).collect();
                    let mut chats = at.lately.chats.iter();
                    Some(RestedThere {
                        sessions: sessions.len(),
                        last: chats.find(|c| c.chat.id == last.session)?.chat.clone(),
                        ago_ms: now_ms.saturating_sub(last.at_ms),
                    })
                };
                on.rested = count(false);
                on.turned_away = count(true);
            }
        }
        board.elsewhere.retain(|e| !e.is_empty());
        board
    }
}

/// A session someone started by name.
struct Session<'a> {
    id: String,
    running: bool,
    on: Vec<&'a String>,
}

fn id_part(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

fn is_check_between_runs(t: &ScheduledTask) -> bool {
    is_check(&t.id) && t.status != "running"
}

/// Whether `text` names `id`, not only a longer id that it is part of.
pub(crate) fn names(text: &str, id: &str) -> bool {
    text.match_indices(id).any(|(at, _)| {
        !text[..at].ends_with(id_part) && !text[at + id.len()..].starts_with(id_part)
    })
}

/// Whether `session`'s board has a place for `m`: not its own words, nor a rest without a reason.
fn shows(m: &Moment, session: &str) -> bool {
    m.session != session && sender_of(&m.key) != Some(session) && !silent(m)
}

/// The session a tool's send or a steer came from: `tool:<tool>:<session>:<call id>:<digest>` or
/// `note:<session>:<random>`, where the session itself may hold colons.
pub(crate) fn sender_of(key: &str) -> Option<&str> {
    match key.split_once(':')? {
        ("tool", rest) => rest.split_once(':')?.1.rsplitn(3, ':').nth(2),
        ("note", rest) => rest.rsplit_once(':').map(|(session, _)| session),
        _ => None,
    }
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
        .filter_map(|(transport, ext)| Some((transport.clone(), ext.clone()?, None)));
    let partners = sent_sessions.iter().filter_map(|session| {
        let (transport, conv) = session.split_once(':')?;
        match arc.chat_identity(transport, conv).ok()? {
            (None, Some(ext), tenant) => Some((transport.to_string(), ext, tenant)),
            _ => None,
        }
    });
    for (transport, ext, tenant) in named.chain(partners) {
        let Some(f) = friends.lookup_in_tenant(&transport, &ext, tenant.as_deref()) else {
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

/// A received message in full or a preview of a running prompt, its links' keys hidden first, so a
/// cut can't leave part of one.
fn asked_text(payload: &Value) -> Option<String> {
    let blocks = payload["params"]["content_blocks"].as_array();
    let text = match blocks {
        Some(blocks) => {
            let texts = blocks.iter().filter(|b| b["kind"] == "text");
            let texts: Vec<_> = texts.filter_map(|b| b["text"].as_str()).collect();
            ouro_core::redact::hide_link_keys(&texts.join(" "))
        }
        None => {
            let prompt = payload["message"].as_str()?;
            ouro_mind::now::prompt_preview(&ouro_core::redact::hide_link_keys(
                &crate::heart::scheduler::from_title(prompt),
            ))
        }
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Who a session is with.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionWith {
    /// The friend's name, the group's, or the sender's id on the channel when no friend has it.
    pub name: String,
    pub friend_id: Option<String>,
    pub group: bool,
}

impl SessionWith {
    fn friend(friend: FriendRecord) -> Self {
        Self {
            name: friend.name,
            friend_id: Some(friend.id),
            group: false,
        }
    }
}

/// Who each of `sessions` is with, in their order; `None` where nothing recorded says.
pub fn who_sessions_are_with(
    arc: &ArcStore,
    bundle_root: &Path,
    sessions: &[&str],
) -> ouro_arc::Result<Vec<Option<SessionWith>>> {
    let labels = Labels::new(arc, bundle_root);
    let friends = labels.friends.records();
    let with = |session: &&str| match session.split_once(':') {
        // A coding tool's session is `mcp:<friend id>:<key>`.
        Some(("mcp", rest)) => {
            let id = rest.split(':').next().unwrap_or(rest);
            let friend = friends.iter().find(|f| f.id == id).cloned();
            Ok(friend.map(SessionWith::friend))
        }
        Some((transport, conv)) => labels.chat(transport, conv),
        None => Ok(None),
    };
    sessions.iter().map(with).collect()
}

/// Who sent each of `messages`, all of them received, in their order: the friend's name, or the
/// sender's id on the channel when no friend has it; `None` where nothing recorded says.
pub fn who_sent(arc: &ArcStore, bundle_root: &Path, messages: &[&Moment]) -> Vec<Option<String>> {
    let labels = Labels::new(arc, bundle_root);
    let sender = |message: &&Moment| {
        let id = message.sender.as_deref()?;
        // A session can go by a bare name; the key a message arrived under starts with its channel.
        let (transport, _) = message.key.split_once(':')?;
        Some(
            labels
                .person(transport, id)
                .unwrap_or_else(|| id.to_string()),
        )
    };
    messages.iter().map(sender).collect()
}

/// What [`Labels::resolve`] says of a part that several ids share, here or on another machine.
pub(crate) const SEVERAL: &str = "is part of several sessions' ids";

fn flat(s: &str) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

fn goes_by(named: &Named, asked: &str) -> bool {
    [named.label(), &named.id, &named.to_string()]
        .iter()
        .any(|s| flat(s) == flat(asked))
}

/// Whether `asked` is only part of `id`: `doctor` of `mcp:local:doctor`.
pub(crate) fn is_part(asked: &str, id: &str) -> bool {
    let part = |id: &str| format!(":{}:", flat(id).replace(['#', '/', ';'], ":"));
    flat(asked) != flat(id) && part(id).contains(&part(asked))
}

/// Names sessions, people and senders as people know them.
pub(crate) struct Labels<'a> {
    arc: &'a ArcStore,
    bundle_root: &'a Path,
    friends: BundleFriends,
}

impl<'a> Labels<'a> {
    pub(crate) fn new(arc: &'a ArcStore, bundle_root: &'a Path) -> Self {
        Self {
            arc,
            bundle_root,
            friends: BundleFriends::new(bundle_root),
        }
    }

    pub(crate) fn person(&self, transport: &str, external_id: &str) -> Option<String> {
        let friend = self.friends.lookup_past(transport, external_id, None);
        friend.map(|f| f.name)
    }

    /// Who the chat `conv` on `transport` is with; `None` for a group without a name, and when
    /// nothing has arrived there.
    fn chat(&self, transport: &str, conv: &str) -> ouro_arc::Result<Option<SessionWith>> {
        Ok(match self.arc.chat_identity(transport, conv)? {
            (Some(name), ..) => Some(SessionWith {
                name,
                friend_id: None,
                group: true,
            }),
            (None, Some(ext), tenant) => Some(
                match self.friends.lookup_past(transport, &ext, tenant.as_deref()) {
                    Some(friend) => SessionWith::friend(friend),
                    None => SessionWith {
                        name: ext,
                        friend_id: None,
                        group: false,
                    },
                },
            ),
            (None, None, _) => None,
        })
    }

    /// Whether `session` is a group, or a chat with a friend who is a person.
    fn with_people(&self, session: &str) -> bool {
        // Agents speak for people over MCP.
        let chat = session.split_once(':').filter(|(t, _)| *t != "mcp");
        let with = chat.and_then(|(transport, conv)| self.chat(transport, conv).ok()?);
        with.is_some_and(|with| {
            let mut friends = self.friends.records().into_iter();
            with.group || friends.any(|f| with.friend_id.as_ref() == Some(&f.id) && !is_agent(&f))
        })
    }

    /// A session as people know it: `imessage group "Book club"`, `imessage chat with Pat`, or
    /// no name for sessions that are not chats (`habit:heartbeat`).
    pub(crate) fn session(&self, session: &str) -> Named {
        let name = session.split_once(':').and_then(|(transport, conv)| {
            let with = self.chat(transport, conv).ok()??;
            if with.group {
                return Some(format!("{transport} group \"{}\"", with.name));
            }
            with.friend_id?;
            Some(format!("{transport} chat with {}", with.name))
        });
        Named {
            id: session.to_string(),
            name,
        }
    }

    /// What is known since `sent` was sent. A group shows only an answer to it: who else has seen
    /// it there isn't known.
    fn since(&self, sent: &Moment, now_ms: u64) -> Option<Since> {
        let ago = |at: u64| now_ms.saturating_sub(at);
        let (transport, conv) = sent.session.split_once(':')?;
        // A thread is its own session, in the chat it is part of.
        let chat = conv.rsplit_once('#').map_or(conv, |(chat, _)| chat);
        let (group, with, tenant) = self.arc.chat_identity(transport, conv).ok()?;
        let friend = |ext: &str| {
            self.friends
                .lookup_in_tenant(transport, ext, tenant.as_deref())
        };
        if let Some(a) = self.arc.answer_to(transport, chat, &sent.key).ok()? {
            return Some(Since::Answered {
                who: friend(&a.sender).map_or_else(|| "someone".into(), |f| f.name),
                reaction: a.reaction,
                ago_ms: ago(a.at_ms),
            });
        }
        let person = friend(&with.filter(|_| group.is_none())?)?;
        // This is about what a person has seen.
        if person.kind.as_deref() == Some("agent") {
            return None;
        }
        let first = local_time::first_since(self.arc, &person, sent.at_ms).ok()?;
        let who = person.name;
        Some(match first {
            Some((at, payload)) => Since::Wrote {
                who,
                words: if payload["refused"] == true {
                    "[model refused this turn]".into()
                } else {
                    asked_text(&payload).unwrap_or_else(|| "[files]".into())
                },
                id: match &payload["params"]["transport_meta"]["message_id"] {
                    Value::Null => None,
                    Value::String(id) => Some(id.clone()),
                    id => Some(id.to_string()),
                },
                ago_ms: ago(at),
            },
            None => Since::Nothing { who },
        })
    }

    /// Who sent a message to `session`, or steered it, from the key it is recorded under.
    pub(crate) fn sender(&self, key: &str, session: &str) -> Named {
        let kind = key.split(':').next().unwrap_or(key);
        match sender_of(key) {
            Some(from) => self.session(from),
            None if kind == "out" => self.session(session),
            None => Named {
                id: if kind == "notice" {
                    "a harness notice"
                } else {
                    kind
                }
                .into(),
                name: None,
            },
        }
    }

    /// Whether `asked` is the whole id or name of the session `id`, as the board writes them.
    pub(crate) fn is_called(&self, id: &str, asked: &str) -> bool {
        goes_by(&self.session(id), asked)
    }

    /// The session `asked` names to `asker`: by its id, its name, both as the board writes them, or
    /// the one id with that part (`doctor` for `mcp:local:doctor`). A name several share is the
    /// one `asker`'s board shows newest, returned with the others; one that fits none is refused
    /// with the closest. One that isn't `shown` to the asker is as good as not there.
    pub(crate) fn resolve(
        &self,
        asked: &str,
        asker: &str,
        running: &[ActiveTurn],
        shown: &Shown,
    ) -> Result<(String, Vec<String>), String> {
        let may = |id: &str| shown.session(self.arc, id);
        if let Some(id) = crate::recorded_session_id(self.bundle_root, asked).filter(|id| may(id)) {
            return Ok((id, Vec::new()));
        }
        // Listing every session reads every message, so an id that has a history goes first.
        if self.arc.has_session_history(asked).unwrap_or(false) && may(asked) {
            return Ok((asked.to_string(), Vec::new()));
        }
        let waiting = self.waiting_task(asked);
        if let Some(id) = waiting
            .map(|id| format!("scheduled:{id}"))
            .filter(|id| may(id))
        {
            return Ok((id, Vec::new()));
        }
        let mut ids = self.arc.sessions().map_err(|e| e.to_string())?;
        for turn in running {
            if !ids.contains(&turn.session_id) {
                ids.insert(0, turn.session_id.clone());
            }
        }
        ids.retain(|id| may(id));
        if ids.iter().any(|id| id == asked) {
            return Ok((asked.to_string(), Vec::new()));
        }
        // Another machine may write the same chat's id its own way.
        let chat = |id: &str| {
            let (transport, conv) = id.split_once(':').filter(|(_, c)| c.contains(';'))?;
            Some((transport.to_string(), same_chat(conv).to_string()))
        };
        if let Some(id) = ids
            .iter()
            .find(|id| chat(asked).is_some_and(|c| chat(id) == Some(c)))
        {
            return Ok((id.clone(), Vec::new()));
        }
        let wanted = flat(asked);
        let mut all: Vec<Named> = ids.iter().map(|id| self.session(id)).collect();
        let mut fit: Vec<&Named> = all.iter().filter(|n| goes_by(n, asked)).collect();
        // A history from before the store kept them.
        if fit.is_empty()
            && crate::session_history_path(self.bundle_root, asked).is_file()
            && may(asked)
        {
            return Ok((asked.to_string(), Vec::new()));
        }
        if fit.is_empty() && wanted.contains(char::is_alphanumeric) {
            fit = all.iter().filter(|n| is_part(asked, &n.id)).collect();
            if fit.len() > 1 {
                let mut lines: Vec<String> =
                    fit.iter().take(CLOSEST).map(|n| format!("- {n}")).collect();
                if fit.len() > CLOSEST {
                    lines.push(format!("- and {} more", fit.len() - CLOSEST));
                }
                return Err(format!(
                    "`{asked}` {SEVERAL}; give the whole id:\n{}",
                    lines.join("\n")
                ));
            }
        }
        if let [first, rest @ ..] = &fit[..] {
            let id = if rest.is_empty() {
                first.id.clone()
            } else {
                self.newest_shown(&fit, asker, running)?
            };
            let others = fit.iter().filter(|n| n.id != id).map(|n| n.id.clone());
            return Ok((id.clone(), others.collect()));
        }
        // Newest first among those that share as many of the words, one line for each name.
        let shared = |n: &Named| {
            let text = flat(&n.to_string());
            wanted.split(' ').filter(|w| text.contains(w)).count()
        };
        all.sort_by_cached_key(|n| std::cmp::Reverse(shared(n)));
        let mut names: Vec<(&Named, usize)> = Vec::new();
        for n in &all {
            match names
                .iter_mut()
                .find(|(first, _)| first.label() == n.label())
            {
                Some((_, more)) => *more += 1,
                None => names.push((n, 0)),
            }
        }
        let related = names.iter().filter(|(n, _)| shared(n) > 0).count();
        let closest: Vec<String> = names
            .iter()
            .take(if related == 0 {
                CLOSEST
            } else {
                related.min(CLOSEST)
            })
            .map(|(n, more)| match more {
                0 => format!("- {n}"),
                _ => format!("- {n}, and {more} more with that name"),
            })
            .collect();
        let which = if related == 0 {
            " or anything like it; the newest"
        } else {
            "; the closest"
        };
        Err(format!(
            "no session is called `{asked}`{which} are:\n{}",
            closest.join("\n")
        ))
    }

    /// The task or watch of this machine that `asked` names, by its id or its session's, and that
    /// can still run. Its session begins with its first turn, which reads what was left for it. A
    /// `refusal-` task never would: its turn starts from a clean history.
    fn waiting_task<'n>(&self, asked: &'n str) -> Option<&'n str> {
        let id = asked.strip_prefix("scheduled:").unwrap_or(asked);
        let task = self.arc.get_scheduled_task(id).ok()??.body;
        let waits = matches!(
            task.status.as_str(),
            "active" | "running" | TASK_WATCHING | TASK_PAUSED
        );
        let elsewhere = match monitors::of(self.arc, id) {
            Some(watch) => monitors::kept_by(self.arc, &task, &watch).is_some(),
            None => self.arc.elsewhere()(task.machine_id.as_deref()),
        };
        (waits && !elsewhere && !id.starts_with("refusal-")).then_some(id)
    }

    /// Which of `fit` `asker`'s board shows newest: in flight, else the last to speak or rest.
    fn newest_shown(
        &self,
        fit: &[&Named],
        asker: &str,
        running: &[ActiveTurn],
    ) -> Result<String, String> {
        let own = Span {
            own: true,
            ..Span::default()
        };
        let said = self.arc.timeline(&own).map_err(|e| e.to_string())?;
        // Oldest first, and the board has only those that were running when the asker started.
        let in_flight = running
            .iter()
            .rev()
            .map(|t| t.session_id.as_str())
            .skip_while(|id| *id != asker);
        let spoke = said
            .iter()
            .filter(|m| shows(m, asker))
            .flat_map(|m| [Some(m.session.as_str()), sender_of(&m.key)])
            .flatten();
        // A board never shows the asker itself, so it is the last resort.
        let ids = || fit.iter().map(|n| n.id.as_str());
        in_flight
            .chain(spoke)
            .chain(ids())
            .filter(|id| *id != asker)
            .find(|id| ids().any(|fit| fit == *id))
            .or_else(|| ids().next())
            .map(str::to_string)
            .ok_or_else(|| "no session fits".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hands::tools::DaemonTools;
    use crate::proprioception::related::Shelf;
    use ouro_core::{ManualClock, ToolCall, ToolContext, ToolExecutor, Trust};
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn another_machines_list_says_that_a_call_is_over() {
        let chat = json!({"id": "voice_pstn:1", "name": null});
        let said = |over| {
            json!({"chats": [{"chat": chat, "newest": {"key": "k", "by": chat, "text": "At 5.",
                "at_ms": 1, "over": over}}], "running": []})
        };
        for over in [true, false] {
            let there = There {
                machine: "m".into(),
                name: "mini".into(),
                heard_ms: 1,
                stopped: false,
                alive: true,
                lately: serde_json::from_value(said(over)).unwrap(),
            };
            let told = told_by(&there);
            assert_eq!(told["chats"][0]["call_is_over"] == true, over, "{told}");
        }
    }

    #[test]
    fn reporting_a_problem_says_who_accepted_and_the_board_agrees() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("agent.json"), "{}").unwrap();
        let arc = Arc::new(ArcStore::open_bundle(root.path()).unwrap());
        arc.set_machine("here").unwrap();
        let steering = Arc::new(Steering::new(Default::default(), Default::default()));
        let clock = Arc::new(ManualClock::new(1_000));
        let tools = DaemonTools::new(root.path().into(), clock.clone())
            .with_store(arc.clone())
            .with_steering(Some(steering.clone()));
        let board = |session: &str, whole| {
            View {
                arc: &arc,
                bundle_root: root.path(),
                steering: &steering,
                session,
                friend_id: None,
                whole,
                shown: Default::default(),
                copies: None,
                hours: 3,
                no_calls: None,
            }
            .board(1_000, None)
            .render()
            .unwrap_or_default()
        };
        let execute = |session: &str, trust, subagent_depth, input| {
            let outcome = tools.execute(
                &ToolCall {
                    id: "test".into(),
                    name: "report_friction".into(),
                    input,
                },
                &ToolContext {
                    bundle_id: "test".into(),
                    session_id: session.into(),
                    trust,
                    approved: false,
                    subagent_depth,
                    action_key: None,
                    room_bytes: None,
                },
            );
            if outcome.is_error {
                json!({"error": outcome.content})
            } else {
                serde_json::from_str(&outcome.content).unwrap()
            }
        };
        let call = |session, trust, input| execute(session, trust, 0, input);
        let report = json!({"component":"tool:review", "severity":"high",
            "board_title":"Stalled reviews", "symptom":"Review queue stopped", "evidence":"private attachment",
            "suggested_fix":"private suggestion", "owner":"made up"});
        board("cli:reporter", true);
        let first = call("cli:reporter", Trust::Family, report.clone());
        let pending = board("cli:worker", true);
        println!("Reporter: {first}\nWorker board: {pending}");
        assert_eq!(first["recorded"], true);
        assert_eq!(first["issue"]["result"], "not_filed");
        assert!(
            first["issue"]["note"]
                .as_str()
                .unwrap()
                .contains("public_title")
        );
        assert_eq!(first["ownership"], "unclaimed");
        assert!(first["receipt"].as_str().unwrap().contains("Nobody"));
        let offer = first["offer"].as_str().unwrap();
        assert!(pending.contains(offer) && pending.contains("1 problem reports ("));
        assert!(pending.contains("` reads the first)"));
        assert!(!pending.contains("private") && !pending.contains("Review queue"));
        assert!(board("cli:mixed", false).is_empty());
        let take = json!({"accept":offer});
        let denied = call("cli:mixed", Trust::Family, take.clone());
        println!("Mixed audience: {denied}");
        assert!(denied["error"].is_string());
        assert!(execute("cli:worker", Trust::Family, 1, take.clone())["error"].is_string());
        assert!(call("cli:worker", Trust::Friend, take.clone())["error"].is_string());
        assert!(call("cli:mixed", Trust::Family, json!({"check":offer}))["error"].is_string());
        assert!(
            call(
                "cli:worker",
                Trust::Family,
                json!({"accept":offer, "owner":"fake"})
            )["error"]
                .is_string()
        );
        let inspected = call("cli:worker", Trust::Family, json!({"check":offer}));
        // Some models fill in every field, with a blank in the ones they don't use.
        let filled = json!({"check":offer, "accept":"", "component":"", "evidence":null});
        assert_eq!(call("cli:worker", Trust::Family, filled), inspected);
        println!("Check: {inspected}");
        assert_eq!(inspected["path"], first["path"]);
        assert_eq!(
            inspected["read_file"]["path"],
            json!(root.path().join(first["path"].as_str().unwrap()))
        );
        let file =
            std::fs::read_to_string(inspected["read_file"]["path"].as_str().unwrap()).unwrap();
        assert!(file.contains("Review queue stopped") && file.contains("private attachment"));
        assert_eq!(inspected["ownership"], "unclaimed");
        let accepted = call("cli:worker", Trust::Family, inspected["to_accept"].clone());
        let current = call("cli:reporter", Trust::Family, json!({"check":offer}));
        assert_eq!(current["owner"], "cli:worker");
        assert!(current["to_accept"].is_null());
        assert_eq!(current["occurrences"], 1);
        let again = call("cli:reporter", Trust::Family, report.clone());
        println!("Worker: {accepted}\nRepeat: {again}");
        assert_eq!(accepted["owner"], "cli:worker");
        assert_eq!(again["owner"], "cli:worker");
        assert!(again["receipt"].as_str().unwrap().contains("cli:worker"));
        assert_eq!(again["ownership"], "accepted");
        assert_eq!(again["offer"], offer);
        assert_eq!(again["occurrences"], 2);
        assert_eq!(again["deduplicated"], true);
        assert!(!board("cli:reporter", true).contains(offer));
        let other = call("cli:reporter", Trust::Family, take.clone());
        assert_eq!(other["owner"], "cli:worker");
        assert_eq!(other["occurrences"], 2);
        let restricted = call("cli:mixed", Trust::Family, report);
        assert_eq!(restricted["ownership"], "accepted");
        assert!(!restricted.to_string().contains("cli:worker"));
        assert!(restricted["offer"].is_null());
        let public = json!({
            "component":"daemon", "severity":"high", "symptom":"private conversation",
            "public_title":"Review queue stalled", "public_body":"Reviews stop moving after restart."
        });
        for result in [
            call("cli:mixed", Trust::Family, public.clone()),
            call("cli:reporter", Trust::Friend, public.clone()),
            execute("cli:reporter", Trust::Family, 1, public.clone()),
        ] {
            assert_eq!(result["recorded"], true);
            assert_eq!(result["issue"]["result"], "not_filed");
            assert!(result["issue"]["note"].as_str().unwrap().contains("Family"));
        }
        let no_desk = call("cli:reporter", Trust::Family, public);
        assert_eq!(no_desk["issue"]["result"], "not_filed");
        assert!(no_desk["issue"]["note"].as_str().unwrap().contains("Desk"));
        let printer = json!({"component":"env:printer", "severity":"low",
            "symptom":"Printer feeds blank pages", "fingerprint":"printer-9"});
        let local = call("cli:mixed", Trust::Friend, printer.clone());
        println!("Without a route: {local}");
        assert_eq!(local["recorded"], true);
        assert_eq!(local["ownership"], "unclaimed");
        assert!(local["offer"].is_null());
        assert!(local["receipt"].as_str().unwrap().contains("locally"));
        assert!(board("cli:worker", true).contains("2 problem reports ("));
        let second = call("cli:reporter", Trust::Family, printer);
        let text = board("cli:worker", true);
        println!("Unrelated report: {second}\nWorker board: {text}");
        // The printer, and the one meant for the public.
        assert!(text.contains("2 problem reports ("));
        assert!(!text.contains("printer-9") && !text.contains("Printer"));
        assert!(text.contains("1 problem report accepted by this session"));
        crate::nerves::friction::link_issue(
            root.path(),
            &second,
            "https://github.com/test/harness/issues/17",
        )
        .unwrap();
        let filed = board("cli:reader", true);
        assert!(filed.contains("2 problem reports ("));
        assert!(!filed.contains("Printer") && !filed.contains("github.com"));
        arc.set_machine("there").unwrap();
        let other_board = board("cli:reader", true);
        assert!(
            other_board.contains("3 problem reports (desk/_friction/)")
                && !other_board.contains(offer)
        );
        let refused = call(
            "cli:reader",
            Trust::Family,
            json!({"accept":second["offer"]}),
        );
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("another machine")
        );
    }

    #[test]
    fn a_fault_reported_again_in_other_words_is_found_and_counted_once() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("agent.json"), "{}").unwrap();
        let arc = Arc::new(ArcStore::open_bundle(root.path()).unwrap());
        arc.set_machine("here").unwrap();
        let steering = Arc::new(Steering::new(Default::default(), Default::default()));
        let tools = DaemonTools::new(root.path().into(), Arc::new(ManualClock::new(1_000)))
            .with_store(arc.clone())
            .with_steering(Some(steering.clone()));
        let board = |session: &str, whole| {
            let view = View {
                arc: &arc,
                bundle_root: root.path(),
                steering: &steering,
                session,
                friend_id: None,
                whole,
                shown: Default::default(),
                copies: None,
                hours: 3,
                no_calls: None,
            };
            view.board(1_000, None).render().unwrap_or_default()
        };
        let call = |session: &str, input: serde_json::Value| {
            let outcome = tools.execute(
                &ToolCall {
                    id: "test".into(),
                    name: "report_friction".into(),
                    input,
                },
                &ToolContext {
                    bundle_id: "test".into(),
                    session_id: session.into(),
                    trust: Trust::Family,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                    room_bytes: None,
                },
            );
            serde_json::from_str(&outcome.content).unwrap_or(json!({"error": outcome.content}))
        };
        let report = |component: &str, symptom: &str| json!({"component":component, "severity":"low", "symptom":symptom});
        board("cli:one", true);
        board("cli:two", true);
        board("cli:mixed", false);

        let first = call("cli:one", report("desk", "Saving a card never answers"));
        assert!(first["already_open"].is_null(), "{first}");
        call("cli:one", report("shepherd", "It lists no sessions"));
        let second = call(
            "cli:two",
            report("mcp:desk", "task_update hangs for minutes"),
        );
        let open = &second["already_open"];
        assert_eq!(open["reports"].as_array().unwrap().len(), 1, "{second}");
        assert_eq!(open["reports"][0]["fingerprint"], first["fingerprint"]);
        assert_eq!(open["reports"][0]["symptom"], "Saving a card never answers");
        assert!(board("cli:one", true).contains("3 problem reports ("));

        // A chat others read is shown none of it.
        let mixed = call("cli:mixed", report("desk", "Desk is slow today"));
        assert!(mixed["already_open"].is_null(), "{mixed}");

        let mut same = open["if_yours_is_one"].clone();
        same["same_as"] = first["fingerprint"].clone();
        assert!(call("cli:mixed", same.clone())["error"].is_string());
        let joined = call("cli:two", same);
        assert_eq!(joined["joined"], true, "{joined}");
        assert_eq!(joined["offer"], first["offer"]);
        assert_eq!(joined["occurrences"], 2);
        // Nor what those words count on now.
        let mixed = call(
            "cli:mixed",
            report("mcp:desk", "task_update hangs for minutes"),
        );
        assert_eq!(mixed["fingerprint"], second["fingerprint"]);
        assert!(mixed["occurrences"].is_null(), "{mixed}");
        let again = call(
            "cli:one",
            report("mcp:desk", "task_update hangs for minutes"),
        );
        assert_eq!(again["fingerprint"], first["fingerprint"], "{again}");
        assert_eq!(again["occurrences"], 4);
        assert!(again["already_open"].is_null());
        assert!(board("cli:one", true).contains("3 problem reports ("));
    }

    #[test]
    fn a_scheduled_turn_in_flight_starts_at_its_own_title() {
        let cut = "… [cut; the rest may include a restriction]";
        for (message, shown) in [
            (
                "[Scheduled Task: Mend the gate (id: gate-7)]\nTriggered at (UTC): now\n\nMend it.",
                format!("Mend the gate{cut}"),
            ),
            (
                "[Scheduled Task: Fix (id: 4)\ntwice (id: gate-7)]\nTriggered at (UTC): now\n\nFix it.",
                format!("Fix (id: 4){cut}"),
            ),
            // A person's own words, though they quote one.
            (
                "[Scheduled Task: Mend (id: gate-7)] failed; don't run it again",
                "[Scheduled Task: Mend (id: gate-7)] failed; don't run it again".into(),
            ),
        ] {
            assert_eq!(asked_text(&json!({ "message": message })), Some(shown));
        }
    }

    #[test]
    fn a_rest_between_steps_is_still_new_to_the_next_look() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("agent.json"), "{}").unwrap();
        let arc = ArcStore::open_bundle(root.path()).unwrap();
        let steering = Steering::new(Default::default(), Default::default());
        let view = View {
            arc: &arc,
            bundle_root: root.path(),
            steering: &steering,
            session: "cli:board",
            friend_id: None,
            whole: true,
            shown: Default::default(),
            copies: None,
            hours: 3,
            no_calls: None,
        };
        let counted = |now| {
            let board = view.board(now, None).render().unwrap_or_default();
            board.contains("sessions that rested since you last looked: 1.")
        };
        assert!(!counted(1_000));
        let rest = json!({"session": "habit:tide", "reason": "low tide, nothing to do"});
        arc.record_rest("tide", &rest, 2_000).unwrap();
        assert_eq!(view.news(3_000), None);
        view.saved(3_000);
        assert!(counted(4_000));
        view.saved(4_000);
        assert!(!counted(5_000));
    }

    #[test]
    fn a_large_board_reuses_the_turns_card_read_and_skips_unrelated_history() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("agent.json"), "{}").unwrap();
        let arc = ArcStore::open_bundle(root.path()).unwrap();
        let steering = Steering::new(Default::default(), Default::default());
        let view = View {
            arc: &arc,
            bundle_root: root.path(),
            steering: &steering,
            session: "cli:board",
            friend_id: None,
            whole: true,
            shown: Default::default(),
            copies: None,
            hours: 3,
            no_calls: None,
        };
        let now = ouro_arc::parse_iso8601_utc_ms("2026-12-20T14:30:00Z").unwrap();
        for n in 0..128 {
            let dir = root.path().join(format!("desk/site/page-{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("task.md"),
                "---\nstatus: processing\nupdated: 2026-12-18T18:30:00Z\n---\n",
            )
            .unwrap();
        }
        for (card, status) in [("held", "paused"), ("over", "done")] {
            let dir = root.path().join("desk/site").join(card);
            std::fs::create_dir_all(&dir).unwrap();
            let page = format!("---\nstatus: {status}\n---\n");
            std::fs::write(dir.join("task.md"), page).unwrap();
        }
        let desk = Desk::seen_by(&view, now, &Shelf::default()).unwrap();
        // A second scan would lose every card. Reading every old lane would hit bad history.
        std::fs::rename(root.path().join("desk"), root.path().join("gone")).unwrap();
        let payload = json!({"session": "unrelated", "message": "hi"});
        let event = ouro_arc::InboundEvent {
            transport: "cli",
            idempotency_key: "old",
            payload: &payload,
        };
        arc.record_inbound(&event, now - 1).unwrap();
        arc.begin_turn("old", 1, now - 1).unwrap();
        arc.complete_turn("old").unwrap();
        arc.put_session_history_blob_cas("unrelated", "{}", 0)
            .unwrap();
        let lane = serde_json::to_string(&[Message::user_text("Draw site/page-2.")]).unwrap();
        arc.put_session_history_blob_cas("artist", &lane, 0)
            .unwrap();
        let task = json!({"id": "later", "title": "Later", "prompt": "Read site/page-1",
            "schedule": "once", "status": "active", "enabled": true, "one_shot": true,
            "created_by_session": "artist"});
        arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, "later", &task)
            .unwrap();
        for (id, prompt) in [
            ("held", "Call Sam about site/held"),
            ("over", "Call Sam about site/over"),
            ("any", "Call Sam"),
        ] {
            let task = json!({"id": id, "title": id, "prompt": prompt, "schedule": "once",
                "status": "active", "enabled": true, "one_shot": false});
            arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, id, &task)
                .unwrap();
            let watch = json!({"job_id": id, "command": "sleep 600", "cwd": "/", "wake_on": "line",
                "pattern": "ACT", "max_wakes": 100, "expires_at_ms": now + 3_600_000});
            arc.put_record(ouro_arc::KIND_JOB_MONITORS, id, &watch)
                .unwrap();
        }
        let board = view.board(now, Some(&desk));
        let text = board.render().unwrap();
        assert!(text.contains("126 idle cards ("), "{text}");
        assert!(!text.contains("unknown"), "{text}");

        arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, "bad", &json!({}))
            .unwrap();
        let text = view.board(now, Some(&desk)).render().unwrap();
        assert!(
            text.contains("unknown") && !text.contains("idle cards"),
            "{text}"
        );
    }
}
