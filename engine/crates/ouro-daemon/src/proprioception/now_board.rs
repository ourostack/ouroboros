//! Reads the "now" board ([`ouro_mind::now`]) every turn carries: the other sessions' turns in
//! flight, what they said and decided lately, and the promises nothing is
//! keeping or that are coming due.
//!
//! Everything comes from what turns and sends already write (`turn_attempts`,
//! `side_effect_journal`, the promise records) and the daemon's live list of running turns, so a
//! send is on every other session's board the moment it is delivered: no reflection or copying
//! has to happen first. A turn reads the board when it starts and the news before each later
//! step, so two sessions running at once see each other's words without either one waiting. What
//! a session already read is in its history, so it is not shown again, except the last thing each
//! chat was sent. The current session's own chat and sends are left off: its history holds them.
//!
//! The agent's other machines tell theirs in their notes ([`Lately`]), so they are on the board
//! too, each with its machine and how old the news is. Nothing here waits for one of them.

use crate::hands::outbound_record::note_read;
use crate::heart::copies::{Copies, There, same_chat};
use crate::heart::monitors;
use crate::heart::obligations::{ASKED, DUE_SOON_MS, PROMISE_KINDS, due_ms, title, unkept};
use crate::local_time;
use crate::nerves::friction::{Backlog, accepted_by, offer_id, severity_rank};
use crate::proprioception::related::{Desk, OpenCards, about};
use crate::proprioception::steering::Steering;
use ouro_arc::{
    ArcStore, JobMonitor, KIND_JOB_MONITORS, KIND_OBLIGATIONS, Mark, Moment, MomentKind,
    RunningInbound, ScheduledTask, Span, TASK_PAUSED, day_from_ms, lifecycle_open, record_due_ms,
    record_time_ms,
};
use ouro_core::{Message, Role, Trust};
use ouro_mind::now::{
    Asked, Due, Earlier, Elsewhere, Ended, Named, NowBoard, Problems, Rested, Sent, Silence, Since,
    Step, Work, Working, gist,
};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::steer::ActiveTurn;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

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
    /// The agent's copies on other machines.
    pub copies: Option<&'a Copies>,
    /// How far back to read (`context.nowBoardHours`).
    pub hours: u64,
}

/// What this machine's sessions are doing and said lately, as its note tells the other machines:
/// a line for each, never a history.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Lately {
    running: Vec<Running>,
    /// Newest first.
    said: Vec<Said>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Running {
    chat: Named,
    who: Option<String>,
    what: Option<String>,
    started_ms: u64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Said {
    key: String,
    chat: Named,
    /// The session that sent it; `None` when it is a reason for saying nothing.
    by: Option<Named>,
    text: String,
    at_ms: u64,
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
        let hours = bundle.agent.context.now_board_hours;
        let span = Span {
            since: Some(Mark::at(window(now_ms, hours))),
            own: true,
            ..Span::default()
        };
        let said = arc.timeline(&span).unwrap_or_default().into_iter();
        Self {
            running: daemon
                .steering
                .active(None)
                .iter()
                .map(|t| {
                    let (ext, what) = answering(t, &running);
                    Running {
                        chat: labels.session(&t.session_id),
                        who: ext.and_then(|ext| labels.person(&t.transport, &ext)),
                        what: what.map(|what| gist(&what)),
                        started_ms: t.started_ms,
                    }
                })
                .collect(),
            said: said
                .filter(|m| m.kind != MomentKind::Rested || !ouro_core::is_silent_reply(&m.text))
                .map(|m| Said {
                    chat: labels.session(&m.session),
                    by: (m.kind == MomentKind::Sent).then(|| labels.sender(&m.key, &m.session)),
                    text: gist(&m.text),
                    at_ms: m.at_ms,
                    key: m.key,
                })
                .collect(),
        }
    }
}

/// Where a board that reads `hours` back begins.
fn window(now_ms: u64, hours: u64) -> u64 {
    now_ms.saturating_sub(hours.saturating_mul(60 * 60 * 1000))
}

/// Who wrote the message turn `t` answers, by their id on its transport, and what it says.
fn answering(t: &ActiveTurn, running: &[RunningInbound]) -> (Option<String>, Option<String>) {
    let asked = running
        .iter()
        .find(|r| session_of(&r.transport, &r.payload).as_deref() == Some(&t.session_id));
    let ext = asked.and_then(|r| r.payload["params"]["sender_external_id"].as_str());
    (
        ext.map(str::to_string),
        asked.and_then(|r| asked_text(&r.payload)),
    )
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
            .filter(|t| t.session_id != self.session)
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
        let (said, sent_sessions) = self.said(now_ms, true);
        let (asked, since) = self.asked(&labels);
        let mut board = NowBoard {
            working,
            asked,
            untold: self.untold(&labels),
            due: self.promises(now_ms),
            waiting: self.waiting(&labels, now_ms),
            promises_dated: self.copies.is_some_and(|copies| !copies.promises_current()),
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
            match arc.pending_family_requests() {
                Ok(ids) => board.family_requests = ids,
                Err(_) => board.family_requests_unknown = true,
            }
            board.problems = self.problems();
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
            let work =
                running.and_then(|rows| self.work(&mut board, since, open, &active, &rows, now_ms));
            board.work_unknown = work.is_err();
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
                None => &mut problems.unclaimed,
            };
            let title = entry["offer"]["title"]
                .as_str()
                .unwrap_or("Reported problem");
            let severity = entry["severity"]
                .as_str()
                .filter(|s| severity_rank(s).is_some());
            list.push(Named {
                id: id.into(),
                name: Some(format!(
                    "{title} ({})",
                    severity.unwrap_or("unknown severity")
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
        chats.retain(|chat, _| chat != self.session && labels.with_people(chat));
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

    /// What people asked for that is still open, oldest first: everyone's where only Family reads,
    /// else only what the person this turn answers asked. With it, the cards and tasks those are on
    /// and when the first was asked.
    fn asked(&self, labels: &Labels<'_>) -> (Vec<Asked>, BTreeMap<String, u64>) {
        let mut asked: Vec<(Option<u64>, Asked)> = self
            .arc
            .list(KIND_OBLIGATIONS)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.body["status"] == ASKED)
            .filter_map(|r| {
                let friend = r.body["origin"]["friendId"].as_str()?;
                let steps = r.body["steps"].as_array().map_or(&[][..], Vec::as_slice);
                let left: Vec<_> = steps
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s["done"].is_null())
                    .filter_map(|(i, s)| {
                        Some(Step {
                            number: i + 1,
                            text: s["step"].as_str()?.to_string(),
                            by: Vec::new(),
                        })
                    })
                    .collect();
                (self.whole || self.friend_id == Some(friend)).then(|| {
                    let at = r.body["createdAt"].as_str();
                    let at = at.and_then(|at| ouro_arc::parse_iso8601_utc_ms(at).ok());
                    let asked = Asked {
                        friend_id: friend.to_string(),
                        who: labels.friend(friend).unwrap_or_else(|| friend.to_string()),
                        words: r.body["words"].as_str().unwrap_or_default().to_string(),
                        done: steps.len() - left.len(),
                        left,
                        paused: false,
                        kept_by: match unkept(self.arc, self.bundle_root, &r.body) {
                            Some(_)
                                if self.whole
                                    && !steps.is_empty()
                                    && r.body["keptBy"].is_null() =>
                            {
                                Err("no card or task for the whole ask".into())
                            }
                            Some(why) => Err(why),
                            None => Ok(r.body["keptBy"].as_str().unwrap_or_default().to_string()),
                        },
                        due: record_due_ms(&r.body).map(day_from_ms),
                        id: r.id.clone(),
                    };
                    (at, asked)
                })
            })
            .collect();
        asked.sort_by_key(|(at, _)| *at);
        let mut since = BTreeMap::new();
        for (at, a) in &asked {
            if let Ok(on) = &a.kept_by {
                since.entry(on.clone()).or_insert(at.unwrap_or(0));
            }
        }
        (asked.into_iter().map(|(_, a)| a).collect(), since)
    }

    /// What was closed as kept with no message named that told the person, to the same readers as
    /// [`Self::asked`]. Promises closed before `told` was kept have none, and are left out.
    fn untold(&self, labels: &Labels<'_>) -> Vec<ouro_mind::now::Untold> {
        let mut closed = self.arc.list(KIND_OBLIGATIONS).unwrap_or_default();
        closed.retain(|r| r.body["status"] == "kept" && r.body["told"] == false);
        let untold = closed.iter().filter_map(|r| {
            let friend = r.body["origin"]["friendId"].as_str()?;
            (self.whole || self.friend_id == Some(friend)).then(|| ouro_mind::now::Untold {
                friend_id: friend.to_string(),
                id: r.id.clone(),
                who: labels.friend(friend).unwrap_or_else(|| friend.to_string()),
                words: r.body["words"]
                    .as_str()
                    .or_else(|| title(&r.body))
                    .unwrap_or_default()
                    .to_string(),
                left: crate::heart::obligations::steps_left(&r.body),
            })
        });
        untold.collect()
    }

    /// What is live on open cards and tasks keeping asks, by what a turn, a task or a watch leaves in
    /// the store anyway. A task or watch counts for each card it names, and for the card of a
    /// session it names or was started by. A habit runs whatever happens, so it counts for none.
    /// Of the agent's other machines it knows only the watches. Beside it come the standing
    /// watches that name no card, on any machine: each may cover any of them.
    fn work(
        &self,
        board: &mut NowBoard,
        mut since: BTreeMap<String, u64>,
        open: &OpenCards,
        active: &[ActiveTurn],
        running: &[RunningInbound],
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        // A paused card can still keep a person's ask. Leave the ask visible, not an idle warning.
        since.retain(|id, _| !id.contains('/') || open.updated.contains_key(id));
        let mut targets: BTreeMap<_, _> =
            since.into_iter().map(|(id, at)| (id, Some(at))).collect();
        for id in open.updated.keys() {
            targets.entry(id.clone()).or_default();
        }
        let mut tasks: Vec<_> = self
            .arc
            .scheduled_tasks()
            .list::<ScheduledTask>()?
            .into_iter()
            .map(|r| r.body)
            .collect();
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
        let nothing_asked = board.asked.iter().all(|a| a.left.is_empty());
        if targets.is_empty() && nothing_asked && !tasks.iter().any(|t| t.status == TASK_PAUSED) {
            return Ok(());
        }
        // A malformed row must not silently disappear and make a card look idle.
        let mut watches = HashMap::new();
        for r in self.arc.list(KIND_JOB_MONITORS)? {
            watches.insert(r.id, serde_json::from_value::<JobMonitor>(r.body)?);
        }
        let tasks_by_id: HashMap<_, _> = tasks.iter().map(|t| (&t.id, t)).collect();
        let mut steps = HashMap::new();
        for ask in &mut board.asked {
            if let Ok(id) = &ask.kept_by {
                ask.paused = open.paused.contains(id);
                if let Some(t) = tasks_by_id.get(id) {
                    ask.paused = (!t.enabled || paused) && t.status == "active";
                    if ask.paused || t.status == "completed" {
                        targets.remove(id);
                    }
                    if t.status == "completed" && !ask.left.is_empty() {
                        ask.kept_by = Err(format!(
                            "scheduled task {id} delivered; check the steps left"
                        ));
                    }
                }
            }
            let on = ask.kept_by.as_ref().ok();
            for step in &mut ask.left {
                steps.insert(format!("{}#{}", ask.id, step.number), (step, on));
            }
        }
        // A step implies its card, never the reverse. Only match original, open
        // positions, not a title, a creator's session or another step's wording.
        let mut mark = |key: &str, by: String| {
            let (step, on) = steps.get_mut(key)?;
            if !step.by.contains(&by) {
                step.by.push(by);
            }
            *on
        };
        tasks.retain(|t| {
            let ours = |m: &JobMonitor| !m.done && monitors::kept_by(self.arc, t, m).is_none();
            let watch = watches.get(&t.id);
            if t.status == TASK_PAUSED && watch.is_some_and(ours) {
                board.paused_watches.push((t.id.clone(), t.prompt.clone()));
            }
            let over =
                |m: &JobMonitor| !ours(m) || monitors::deadline(m).is_some_and(|at| now_ms >= at);
            monitors::live_on_board(t, watch, paused) && !watch.is_some_and(over)
        });
        if targets.is_empty() && nothing_asked {
            return Ok(());
        }
        tasks.sort_by_key(|t| t.next_run_ms.unwrap_or(u64::MAX));
        let live: Vec<(&ScheduledTask, String)> = tasks
            .iter()
            .map(|t| {
                let command = watches.get(&t.id).map_or("", |m| &m.command);
                let by = t.created_by_session.as_deref().unwrap_or_default();
                let words = [&t.id, &t.title, &t.prompt, command, by].join("\n");
                (t, words)
            })
            .collect();
        let mut sessions = self.sessions(&targets, active, running, &live)?;
        {
            let own = self.steering.own();
            for s in sessions.iter_mut().filter(|s| s.running) {
                let Some(turn) = own.get(&s.id) else { continue };
                for key in &turn.promise_steps {
                    if let Some(id) = mark(key, format!("session {}", s.id)) {
                        s.on.push(id);
                    }
                }
            }
        }
        for (on, watch) in &mut there {
            for key in &watch.steps {
                if let Some(id) = mark(key, format!("watch {} on {on}", watch.id)) {
                    watch.cards.push(id.clone());
                }
            }
        }
        let mut assigned = HashSet::new();
        for (task, words) in &live {
            let watch = watches.get(&task.id);
            let kind = if watch.is_some() { "watch" } else { "task" };
            let mut named_card = false;
            for key in monitors::assigned_steps(task) {
                if let Some(id) = mark(key, format!("{kind} {}", task.id)) {
                    assigned.insert((&task.id, id));
                    named_card |= open.updated.contains_key(id);
                }
            }
            if !named_card
                && watch.is_some_and(|m| m.max_wakes > 1)
                && !open.updated.keys().any(|id| names(words, id))
            {
                board.unnamed.push(task.prompt.clone());
            }
        }
        for (on, watch) in &there {
            if watch.standing && watch.cards.is_empty() {
                board.unnamed.push(place(on, &watch.what));
            }
        }
        board.work = targets
            .iter()
            .filter_map(|(id, asked)| {
                let on: Vec<&Session> = sessions.iter().filter(|s| s.on.contains(&id)).collect();
                let mut work = Work {
                    id: id.clone(),
                    updated_ago_ms: open
                        .updated
                        .get(id)
                        .copied()
                        .flatten()
                        .and_then(|at| now_ms.checked_sub(at)),
                    ..Work::default()
                };
                for (task, words) in &live {
                    if !assigned.contains(&(&task.id, id))
                        && !names(words, id)
                        && !on.iter().any(|s| names(words, &s.id))
                    {
                        continue;
                    }
                    // A watch's title is only its job's id.
                    let watch = watches.contains_key(&task.id);
                    let what = if watch { &task.prompt } else { &task.title };
                    if task.status == "running" {
                        work.running.push(what.clone());
                    } else {
                        let at = task.next_run_ms.map(|at| at.saturating_sub(now_ms));
                        work.wakes.push((what.clone(), at));
                    }
                }
                for (on, w) in there.iter().filter(|(_, w)| w.cards.contains(id)) {
                    work.wakes.push((place(on, &w.what), None));
                }
                for s in on {
                    if s.running {
                        work.running.push(s.id.clone());
                    } else if asked.is_some_and(|at| s.at >= at)
                        && !live.iter().any(|(_, w)| names(w, &s.id))
                    {
                        work.ended.push(Ended {
                            session: s.id.clone(),
                            ago_ms: now_ms.saturating_sub(s.at),
                            silent: s.silent,
                        });
                    }
                }
                (asked.is_some() || work.idle()).then_some(work)
            })
            .collect();
        Ok(())
    }

    /// Only asks need ended sessions. For other cards, read a lane's history only if it's
    /// running or a live task or watch names it.
    fn sessions<'a>(
        &self,
        since: &'a BTreeMap<String, Option<u64>>,
        active: &[ActiveTurn],
        running: &[RunningInbound],
        live: &[(&ScheduledTask, String)],
    ) -> ouro_arc::Result<Vec<Session<'a>>> {
        let active = active.iter().filter(|t| !t.session_id.contains(':'));
        let mut sessions: BTreeMap<String, (u64, bool)> = active
            .map(|t| (t.session_id.clone(), (t.started_ms, true)))
            .collect();
        if let Some(&first) = since.values().flatten().min() {
            for (id, at) in self.arc.named_sessions(first)? {
                sessions.entry(id).or_insert((at, false));
            }
        }
        if !live.is_empty() {
            // A live task can belong to a lane whose last turn predates the first ask.
            // Index task words once instead of rescanning every prompt for every past lane.
            let words: HashSet<_> = live
                .iter()
                .flat_map(|(_, text)| text.split(|c| !id_part(c)))
                .collect();
            for id in self.arc.named_history_ids()? {
                if words.contains(id.as_str())
                    || (!id.chars().all(id_part) && live.iter().any(|(_, text)| names(text, &id)))
                {
                    sessions.entry(id).or_insert((0, false));
                }
            }
        }
        sessions
            .into_iter()
            .map(|(id, (at, is_running))| {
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
                        since
                            .keys()
                            .filter(|c| names(&brief, c))
                            .collect::<Vec<_>>()
                    })
                    .find(|cards| !cards.is_empty());
                Ok(Session {
                    on: named.unwrap_or_else(|| {
                        let found = about(&history).and_then(|id| since.get_key_value(id));
                        found.into_iter().map(|(id, _)| id).collect()
                    }),
                    silent: silent(&said),
                    running: is_running,
                    id,
                    at,
                })
            })
            .collect()
    }

    /// Every open promise nothing is keeping, and any due within [`DUE_SOON_MS`], soonest due
    /// first. None is left out or only counted: the board is what keeps a promise from going
    /// quiet. It shows where only Family reads, and to the friend it was made to.
    fn promises(&self, now_ms: u64) -> Vec<Due> {
        let mut due: Vec<(Option<u64>, Due)> = Vec::new();
        for kind in PROMISE_KINDS {
            for r in self.arc.list(kind).unwrap_or_default() {
                if lifecycle_open(kind, &r.body) != Some(true) || r.body["status"] == ASKED {
                    continue;
                }
                let at = due_ms(record_due_ms(&r.body), record_time_ms(&r.body));
                let soon = at.is_some_and(|at| at <= now_ms.saturating_add(DUE_SOON_MS));
                let unkept = unkept(self.arc, self.bundle_root, &r.body);
                let theirs = kind == KIND_OBLIGATIONS
                    && self.friend_id.is_some()
                    && self.friend_id == r.body["origin"]["friendId"].as_str();
                if (self.whole || theirs) && (soon || unkept.is_some()) {
                    let promise = Due {
                        friend_id: r.body["origin"]["friendId"].as_str().map(str::to_string),
                        title: title(&r.body).unwrap_or(&r.id).to_string(),
                        id: r.id,
                        day: at.map(day_from_ms),
                        overdue: at.is_some_and(|at| at < now_ms),
                        unkept,
                    };
                    due.push((at, promise));
                }
            }
        }
        due.sort_by_key(|(at, _)| *at);
        due.into_iter().map(|(_, d)| d).collect()
    }

    /// What the other sessions said and decided since this one last looked, for its running turn.
    pub(crate) fn news(&self, now_ms: u64) -> Option<String> {
        self.said(now_ms, false).0.render_news()
    }

    /// The turn's history is saved, so what [`Self::board`] and [`Self::news`] showed is read.
    pub(crate) fn saved(&self, now_ms: u64) {
        self.steering.saved((self.session, self.whole), now_ms);
    }

    /// The sends and rests this session has not seen, newest first, and the sessions sent to.
    /// At a turn's `start`, each chat's last send is there even when it has been seen. A first
    /// look has each chat's newest and a count of the older ones.
    fn said(&self, now_ms: u64, start: bool) -> (NowBoard, Vec<String>) {
        let since = window(now_ms, self.hours);
        // Same-chat sends already live in history. Other moments have no audience proof here.
        let mut moments = if self.whole {
            self.arc
                .timeline(&Span {
                    since: Some(Mark::at(since)),
                    own: true,
                    ..Span::default()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        moments.retain(|m| shows(m, self.session));
        // What another machine sent in this very chat is news here: this history doesn't hold it.
        let there = match self.copies {
            Some(copies) if self.whole => copies.elsewhere(),
            _ => Vec::new(),
        };
        let mut from: Vec<Option<(usize, &Said)>> = vec![None; moments.len()];
        for (on, there) in there.iter().enumerate() {
            for said in there.lately.said.iter().filter(|s| s.at_ms >= since) {
                from.push(Some((on, said)));
                moments.push(Moment {
                    kind: match said.by {
                        Some(_) => MomentKind::Sent,
                        None => MomentKind::Rested,
                    },
                    // A copied database has the first machine's keys.
                    key: format!("{} on {}", said.key, there.machine),
                    message_id: None,
                    session: said.chat.id.clone(),
                    sender: None,
                    text: said.text.clone(),
                    at_ms: said.at_ms,
                });
            }
        }
        let (unseen, first) =
            self.steering
                .look((self.session, self.whole), &moments, (since, now_ms), start);
        let labels = Labels::new(self.arc, self.bundle_root);
        let mut board = NowBoard {
            hours: self.hours,
            all_family: self.whole,
            session: Some(self.session.into()),
            direct_friend: self.friend_id.map(str::to_string),
            elsewhere: there.iter().map(|t| elsewhere(t, now_ms)).collect(),
            ..NowBoard::default()
        };
        // Per chat: its newest moment, whether a send came by, and how many were only counted.
        let mut chats: BTreeMap<(Option<usize>, String), (String, bool, usize)> = BTreeMap::new();
        for (m, from) in moments.into_iter().zip(from) {
            let ago_ms = now_ms.saturating_sub(m.at_ms);
            let chat = (from.map(|(on, _)| on), m.session.clone());
            let newest = !chats.contains_key(&chat);
            let (_, sent, counted) = chats.entry(chat).or_insert_with(|| {
                let key = from.map_or(&m.key, |(_, said)| &said.key);
                (key.clone(), false, 0)
            });
            let new = unseen.contains(&m.key);
            let whole = new && (newest || (self.whole && !first));
            let last_send = m.kind == MomentKind::Sent && !std::mem::replace(sent, true) && start;
            if let Some((on, said)) = from {
                let on = &mut board.elsewhere[on];
                match &said.by {
                    Some(by) if whole || last_send => on.sent.push(Sent {
                        chat: said.chat.clone(),
                        by: by.clone(),
                        text: m.text,
                        ago_ms,
                        since: None,
                    }),
                    None if whole => on.rested.push(Rested {
                        chat: said.chat.clone(),
                        reason: m.text,
                        ago_ms,
                    }),
                    _ if new => *counted += 1,
                    _ => {}
                }
            } else if m.kind == MomentKind::Sent && (whole || last_send) {
                board.sent.push(Sent {
                    chat: labels.session(&m.session),
                    by: labels.sender(&m.key, &m.session),
                    since: labels.since(&m, now_ms),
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
        for ((on, session), (newest, _, count)) in &chats {
            if *count == 0 {
                continue;
            }
            let earlier = |chat| Earlier {
                chat,
                until: newest.clone(),
                count: *count,
            };
            match on {
                Some(on) => {
                    // Only that machine may know who the chat is with.
                    let mut said = there[*on].lately.said.iter();
                    if let Some(said) = said.find(|s| s.chat.id == *session) {
                        board.elsewhere[*on]
                            .earlier
                            .push(earlier(said.chat.clone()));
                    }
                }
                None => board.earlier.push(earlier(labels.session(session))),
            }
        }
        // One that is up and has nothing to tell takes no line.
        board.elsewhere.retain(|e| {
            e.silence.is_some()
                || !e.working.is_empty()
                || !e.sent.is_empty()
                || !e.rested.is_empty()
                || !e.earlier.is_empty()
        });
        let sent_to = chats
            .into_iter()
            .filter(|((on, _), (_, sent, _))| on.is_none() && *sent)
            .map(|((_, session), _)| session)
            .collect();
        (board, sent_to)
    }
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

/// A session someone started by name.
struct Session<'a> {
    id: String,
    /// When its last turn started.
    at: u64,
    running: bool,
    silent: bool,
    on: Vec<&'a String>,
}

/// Whether the last turn in `said` ended with no answer: none in words, none sent, and no reason
/// given for resting.
fn silent(said: &[Message]) -> bool {
    let turn = said
        .iter()
        .rposition(|m| m.role == Role::User && !crate::spoken_text(m).trim().is_empty())
        .map_or(said, |at| &said[at..]);
    let nothing = |t: &str| t.trim().is_empty() || ouro_core::is_silent_reply(t);
    let answered = |m: &Message| {
        m.tool_uses().iter().any(|(_, name, input)| match *name {
            "send_message" => true,
            "rest" => !nothing(input["reason"].as_str().unwrap_or_default()),
            _ => false,
        })
    };
    let last = turn.iter().rfind(|m| m.role == Role::Assistant);
    last.is_some_and(|m| nothing(&m.text())) && !turn.iter().any(answered)
}

fn id_part(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// Whether `text` names `id`, not only a longer id that it is part of.
fn names(text: &str, id: &str) -> bool {
    text.match_indices(id).any(|(at, _)| {
        !text[..at].ends_with(id_part) && !text[at + id.len()..].starts_with(id_part)
    })
}

/// Whether `session`'s board has a place for `m`: not its own words, nor a rest without a reason.
fn shows(m: &Moment, session: &str) -> bool {
    m.session != session
        && sender_of(&m.key) != Some(session)
        && !(m.kind == MomentKind::Rested && ouro_core::is_silent_reply(&m.text))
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

/// A received message in full or a preview of a running prompt.
fn asked_text(payload: &Value) -> Option<String> {
    let blocks = payload["params"]["content_blocks"].as_array();
    let text = match blocks {
        Some(blocks) => blocks
            .iter()
            .filter(|b| b["kind"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        None => ouro_mind::now::prompt_preview(payload["message"].as_str()?),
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

/// What [`Labels::resolve`] says of a part that several ids share, here or on another machine.
pub(crate) const SEVERAL: &str = "is part of several sessions' ids";

fn flat(s: &str) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    words.join(" ").to_lowercase()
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

    fn friend(&self, id: &str) -> Option<String> {
        let mut records = self.friends.records().into_iter();
        records.find(|f| f.id == id).map(|f| f.name)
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
            with.group
                || friends.any(|f| {
                    with.friend_id.as_ref() == Some(&f.id) && f.kind.as_deref() != Some("agent")
                })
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

    /// The session `asked` names to `asker`: by its id, its name, both as the board writes them, or
    /// the one id with that part (`doctor` for `mcp:local:doctor`). A name several share is the
    /// one `asker`'s board shows newest, returned with the others; one that fits none is refused
    /// with the closest.
    pub(crate) fn resolve(
        &self,
        asked: &str,
        asker: &str,
        running: &[ActiveTurn],
    ) -> Result<(String, Vec<String>), String> {
        if let Some(id) = crate::recorded_session_id(self.bundle_root, asked) {
            return Ok((id, Vec::new()));
        }
        // Listing every session reads every message, so an id that has a history goes first.
        if self.arc.has_session_history(asked).unwrap_or(false) {
            return Ok((asked.to_string(), Vec::new()));
        }
        let mut ids = self.arc.sessions().map_err(|e| e.to_string())?;
        for turn in running {
            if !ids.contains(&turn.session_id) {
                ids.insert(0, turn.session_id.clone());
            }
        }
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
        let mut fit: Vec<&Named> = all
            .iter()
            .filter(|n| {
                [n.label(), &n.id, &n.to_string()]
                    .iter()
                    .any(|s| flat(s) == wanted)
            })
            .collect();
        // A history from before the store kept them.
        if fit.is_empty() && crate::session_history_path(self.bundle_root, asked).is_file() {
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
    use ouro_core::{ManualClock, ToolCall, ToolContext, ToolExecutor, Trust};
    use serde_json::json;
    use std::sync::Arc;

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
                copies: None,
                hours: 3,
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
        assert_eq!(first["ownership"], "unclaimed");
        assert!(first["receipt"].as_str().unwrap().contains("Nobody"));
        let offer = first["offer"].as_str().unwrap();
        assert!(pending.contains(offer) && pending.contains("Nobody"));
        assert!(pending.contains("Stalled reviews (high)"));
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
        let printer = json!({"component":"env:printer", "severity":"low",
            "symptom":"Printer feeds blank pages", "fingerprint":"printer-9"});
        let local = call("cli:mixed", Trust::Friend, printer.clone());
        println!("Without a route: {local}");
        assert_eq!(local["recorded"], true);
        assert_eq!(local["ownership"], "unclaimed");
        assert!(local["offer"].is_null());
        assert!(local["receipt"].as_str().unwrap().contains("locally"));
        assert!(board("cli:worker", true).contains("without a worker offer: 1"));
        let second = call("cli:reporter", Trust::Family, printer);
        let text = board("cli:worker", true);
        println!("Unrelated report: {second}\nWorker board: {text}");
        assert!(text.contains(second["offer"].as_str().unwrap()));
        assert!(!text.contains("printer-9") && !text.contains("Printer"));
        assert!(text.contains("Accepted by this board's session, still open: Stalled reviews"));
        arc.set_machine("there").unwrap();
        let other_board = board("cli:reader", true);
        assert!(other_board.contains("another machine") && !other_board.contains(offer));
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
            copies: None,
            hours: 3,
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
        let desk = Desk::seen_by(&view, now).unwrap();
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
        let text = view.board(now, Some(&desk)).render().unwrap();
        assert!(text.contains("site/page-0 (updated 44h ago)"), "{text}");
        assert!(text.ends_with("; 122 more"), "{text}");
        assert!(!text.contains("unknown"), "{text}");

        arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, "bad", &json!({}))
            .unwrap();
        let text = view.board(now, Some(&desk)).render().unwrap();
        assert!(
            text.contains("unknown") && !text.contains("nothing I can see"),
            "{text}"
        );
    }
}
