//! Finishing what a copy that went quiet was in the middle of (#5053).
//!
//! A message only one machine gets is answered there. When that machine dies in the middle, its
//! last note still names the turn and what was asked. Each other copy that has read the notes and
//! not heard it for [`SILENT`] makes the same one-shot task of it, and the copies settle who runs
//! that as they do for any task. No copy holds the job: should two be on it at once, each send is
//! announced before it goes, and of two to the same person one gives way
//! ([`Copies::gives_way`]).
//!
//! The turn that carries on belongs to the chat it was asked in: it is shown what was sent from
//! there and the others are told of its sends as from there. When the first copy is back it
//! leaves the job alone ([`Copies::carried`]).

use super::{
    Copies, FORGOTTEN, HEARD_BY_EVERY_COPY, Here, NOTE_TURNS, NOTE_WINDOW, Peer, SILENT, Say,
    State, lock,
};
use crate::TurnRequest;
use crate::hands::tools::in_chat;
use crate::heart::scheduler::is_occurrence;
use ouro_arc::{RecentTurn, ScheduledTask, TurnStatus, answers, format_iso8601_utc};
use ouro_core::exec::Trust;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const CARRY_ON: &str = "carry-on-";

/// A turn under way that another copy can finish, with what that takes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Unfinished {
    key: String,
    session: String,
    started_ms: u64,
    asked: String,
    trust: Trust,
    /// The sense its message came in on, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sense: Option<String>,
    /// The messages that joined it after it began, by key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    joined: Vec<String>,
}

/// What becomes of a task that carries on another copy's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CarryOn {
    /// It is needed, or it is no such task.
    Needed,
    /// The copy it was made for is back on its turn.
    Leave,
    /// Nothing is left to carry on.
    Over,
}

/// The start of the id of each task that carries on the turn `key`.
fn carries(key: &str) -> String {
    let hash = Sha256::digest(answers(key).as_bytes());
    let hash: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{CARRY_ON}{hash}-")
}

/// When such a task `id` is first due: when the turn it carries on began, on every copy.
fn due_ms(id: &str) -> Option<u64> {
    let (_, at) = id.strip_prefix(CARRY_ON)?.rsplit_once('-')?;
    at.parse().ok()
}

/// The id of the carrying task that the turn `key` runs, if it runs one.
fn task_of(key: &str) -> Option<&str> {
    let id = key.strip_prefix("scheduled:")?.rsplit_once(':')?.0;
    id.starts_with(CARRY_ON).then_some(id)
}

/// Whether a turn in `session` carries on another copy's.
fn carries_on(session: &str) -> bool {
    let id = session.strip_prefix("scheduled:");
    id.is_some_and(|id| id.starts_with(CARRY_ON))
}

/// What was `asked`, with a word on the `count` files that came with it and stay on `name`.
fn with_files(asked: &str, count: usize, name: &str) -> String {
    match count {
        0 => asked.to_string(),
        1 => format!("{asked}\n[It came with a file, which is on {name}.]"),
        n => format!("{asked}\n[It came with {n} files, which are on {name}.]"),
    }
}

impl Peer {
    /// Whether the notes were read long enough after its last one to call it gone.
    fn gone(&self, state: &State) -> bool {
        state.read_ms.saturating_sub(self.moved_ms) >= SILENT
    }
}

impl State {
    /// The ids of the carrying tasks the other copies are on or finished. One that failed there
    /// gave the person nothing, so it stands in nobody's way.
    fn carried_on(&self) -> HashSet<&str> {
        let notes = self.peers.values().map(|p| &p.note);
        notes
            .flat_map(|n| {
                let begun = n.turns.iter();
                let begun = begun.filter(|t| matches!(t.state.as_str(), "running" | "done"));
                let begun = begun.filter_map(|t| task_of(&t.key));
                n.carried.iter().map(String::as_str).chain(begun)
            })
            .collect()
    }

    /// The ids of the carrying tasks another copy began, however they went: what one that failed
    /// had sent by then still went out for the same job.
    fn begun_there(&self) -> HashSet<&str> {
        let turns = self.peers.values().flat_map(|p| &p.note.turns);
        let mut begun = self.carried_on();
        begun.extend(turns.filter_map(|t| task_of(&t.key)));
        begun
    }

    /// Whether the others may have called this copy gone since its last note.
    pub(super) fn was_silent(&self, now: u64) -> bool {
        self.noted_ms != 0 && now.saturating_sub(self.noted_ms) >= SILENT
    }

    /// What this copy was in the middle of, by the note that whoever took it up went by.
    fn left_open(&self, now: u64) -> &[Unfinished] {
        match self.was_silent(now) {
            true => &self.told_of,
            false => &self.was_on,
        }
    }
}

impl Copies {
    /// Those of `turns` that another copy could finish, one a restart cut off included until it
    /// goes on. A guest's isn't: it could read nothing of the chat it was asked in here. Nor is a
    /// command, or an answer beside a busy turn.
    pub(super) fn unfinished(
        &self,
        turns: &[RecentTurn],
        here: &Here,
    ) -> ouro_arc::Result<Vec<Unfinished>> {
        let mut found = Vec::new();
        let was_on = lock(&self.state).was_on.clone();
        for turn in turns.iter().filter(|t| !is_occurrence(&t.key)) {
            let Some(started_ms) = turn.started_ms else {
                continue;
            };
            let under_way = match turn.state.as_str() {
                "running" => true,
                "open" => (self.store.turn_attempt(&turn.key)?)
                    .is_some_and(|t| t.attempts > 0 && t.is_in_progress()),
                _ => false,
            };
            if !under_way {
                continue;
            }
            let name = &self.place.name;
            let one = if let Some(ask) = here.asks.get(&turn.key) {
                let session = here.sessions.get(&turn.key).map(|(session, _)| session);
                session.map(|session| Unfinished {
                    key: turn.key.clone(),
                    session: session.clone(),
                    started_ms,
                    asked: with_files(&ask.text, ask.files, name),
                    trust: ask.trust,
                    sense: Some(ask.sense_id.clone()),
                    joined: ask.joined.clone(),
                })
            } else {
                let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
                let payload = self.store.find_payload(sql, &[&turn.key])?;
                let payload = payload.filter(|p| p["command"] != true && p["sense_id"].is_null());
                let req = payload.and_then(|p| serde_json::from_value::<TurnRequest>(p).ok());
                if let Some(req) = req.filter(|req| req.beside.is_none()) {
                    let together = self.store.waited_together(&turn.key)?;
                    let together: Vec<String> =
                        together.into_iter().map(|(said, _)| said).collect();
                    let asked = if together.is_empty() {
                        req.message
                    } else {
                        together.join("\n\n")
                    };
                    Some(Unfinished {
                        key: turn.key.clone(),
                        session: req.session,
                        started_ms,
                        asked: with_files(&asked, req.media.len(), name),
                        trust: req.trust,
                        sense: None,
                        joined: Vec::new(),
                    })
                } else {
                    // A chat's turn goes on only once its sense is back.
                    was_on.iter().find(|u| u.key == turn.key).cloned()
                }
            };
            found.extend(one.filter(|u| !u.trust.is_guest() && !u.asked.trim().is_empty()));
        }
        Ok(found)
    }

    /// Whether the newest run of the carrying task `id` that began here is under way, cut off or
    /// done, rather than failed. `None` when none began. Each try after a failure is a run of its
    /// own.
    fn last_run(&self, id: &str) -> ouro_arc::Result<Option<bool>> {
        let sql = "SELECT json_object('on', t.status = 'running' OR t.last_error IS NULL) \
                   FROM turn_attempts t \
                   JOIN inbound_journal i ON i.idempotency_key = t.inbound_key \
                   WHERE t.attempts > 0 AND t.inbound_key > 'scheduled:' || ?1 || ':' \
                   AND t.inbound_key < 'scheduled:' || ?1 || ';' ORDER BY i.seq DESC LIMIT 1";
        let run = self.store.find_payload(sql, &[id])?;
        Ok(run.map(|run| run["on"] == 1))
    }

    /// Whether the carrying task `id` is in hand here: on it, done, or the person who asked has,
    /// or may have, heard from it before it failed.
    fn in_hand(&self, id: &str, now: u64) -> ouro_arc::Result<bool> {
        let run = self.last_run(id)?;
        Ok(run.is_some_and(|on| on || self.told_the_asker(id, now)))
    }

    /// The ids of the carrying tasks in hand here, kept as long as a copy that was away may come
    /// back to its turn.
    pub(super) fn carried_here(
        &self,
        tasks: &[ScheduledTask],
        now: u64,
    ) -> ouro_arc::Result<Vec<String>> {
        let mut begun = Vec::new();
        for task in tasks {
            let lately = due_ms(&task.id).is_some_and(|at| now.saturating_sub(at) < FORGOTTEN);
            if lately && self.in_hand(&task.id, now)? {
                begun.push(task.id.clone());
            }
        }
        Ok(begun)
    }

    /// Makes a task of each turn a copy that went quiet left unfinished, unless somebody has it.
    /// Every copy makes the same one.
    pub(crate) fn carry_on(&self) -> ouro_arc::Result<()> {
        let now = self.clock.now_ms();
        let connected = (self.here)().senses;
        let left: Vec<(String, Unfinished)> = {
            let state = lock(&self.state);
            if state.unsure(now) {
                return Ok(());
            }
            let gone = state.peers.values().filter(|p| p.gone(&state));
            gone.flat_map(|p| p.note.unfinished.iter().map(|u| (&p.note.name, u)))
                .filter(|(_, u)| now.saturating_sub(u.started_ms) < NOTE_WINDOW)
                .filter(|(_, u)| {
                    let mut live = state.peers.values().filter(|p| !p.gone(&state));
                    // Each copy that has the message answers it itself ([`Copies::turn_of`]).
                    let heard = u.sense.as_deref().is_some_and(|sense| {
                        HEARD_BY_EVERY_COPY.contains(&sense)
                            && (connected.iter().any(|s| s == sense)
                                || live.clone().any(|p| p.has_sense(sense)))
                    });
                    !heard
                        && !state.any_says(&u.key, |t| t.state == "done")
                        && !live.any(|p| p.note.unfinished.iter().any(|l| l.key == u.key))
                })
                .map(|(name, u)| (name.clone(), u.clone()))
                .collect()
        };
        lock(&self.state).carries_on = !left.is_empty();
        for (name, turn) in left {
            let id = format!("{}{}", carries(&turn.key), turn.started_ms);
            let mine = self.store.turn_attempt(&turn.key)?;
            if mine.is_some_and(|t| matches!(t.status, TurnStatus::Completed | TurnStatus::Running))
                || self.store.get_scheduled_task(&id)?.is_some()
            {
                continue;
            }
            self.store
                .create_scheduled_task(&task_for(id, &name, turn))?;
        }
        Ok(())
    }

    /// Whether the task `id` is still to run. In hand on any copy, it is finished like any task.
    /// After a failure that told the person nothing, the copy it was made for may have gone on.
    pub(crate) fn still_carries(&self, id: &str) -> ouro_arc::Result<CarryOn> {
        let Some(at) = due_ms(id) else {
            return Ok(CarryOn::Needed);
        };
        if self.in_hand(id, self.clock.now_ms())? {
            return Ok(CarryOn::Needed);
        }
        let begun = self.last_run(id)?.is_some();
        let state = lock(&self.state);
        if state.carried_on().contains(id) {
            return Ok(CarryOn::Needed);
        }
        let with_it = |gone: bool| {
            let mut peers = state.peers.values().filter(|p| p.gone(&state) == gone);
            peers.any(|p| {
                let mut turns = p.note.unfinished.iter();
                turns.any(|u| id == format!("{}{}", carries(&u.key), u.started_ms))
            })
        };
        // Once begun here, that copy may have marked its turn done only to leave it to this one.
        let done = state.peers.values().flat_map(|p| &p.note.turns).any(|t| {
            t.state == "done"
                && (!begun || t.went_out == Some(true))
                && id == format!("{}{at}", carries(&t.key))
        });
        Ok(if done {
            CarryOn::Over
        } else if with_it(false) {
            CarryOn::Leave
        } else if begun || with_it(true) {
            CarryOn::Needed
        } else {
            CarryOn::Over
        })
    }

    /// [`Self::still_carries`], after reading the notes again unless it is in hand here: the copy
    /// it was made for may have answered since.
    pub(crate) fn carries_now(&self, id: &str) -> ouro_arc::Result<CarryOn> {
        if due_ms(id).is_some() && !self.in_hand(id, self.clock.now_ms())? {
            let _ = self.read(&(self.here)().senses);
        }
        self.still_carries(id)
    }

    /// For a turn in `session` that carries on another copy's and writes to the chat that one was
    /// asked in: the turn, and who has it, once that copy has answered it after all. Marked done
    /// alone it may only have been left to this one.
    pub(super) fn answered_after_all(
        &self,
        session: &str,
        sense: &str,
        to: &str,
    ) -> Option<(String, String)> {
        if !carries_on(session) || !in_chat(&self.asked_in(session), sense, to) {
            return None;
        }
        let _ = self.read(&(self.here)().senses);
        let id = session.strip_prefix("scheduled:")?;
        let state = lock(&self.state);
        state.peers.values().find_map(|p| {
            let mut turns = p.note.turns.iter();
            let turn = turns.find(|t| {
                t.state == "done" && t.went_out == Some(true) && id.starts_with(&carries(&t.key))
            })?;
            Some((turn.key.clone(), p.note.name.clone()))
        })
    }

    /// Whether a copy carried on the turn `key`, this one included. Should that one die in turn,
    /// its task is finished by the next, so nobody goes back to the turn itself.
    pub(super) fn carried(&self, key: &str) -> bool {
        let task = carries(key);
        let theirs = {
            let state = lock(&self.state);
            state.carried_on().iter().any(|id| id.starts_with(&task))
        };
        theirs || {
            let mut mine = self.store.list_scheduled_tasks().unwrap_or_default();
            mine.retain(|t| t.id.starts_with(&task));
            !mine.is_empty()
                && (self.carried_here(&mine, self.clock.now_ms()))
                    .is_ok_and(|begun| !begun.is_empty())
        }
    }

    /// Whether this copy goes on with its own turn `key` after a restart. It first tells the
    /// others it is back and reads what they did, though not for ever. A message that had joined
    /// a turn goes the way of that turn.
    pub(super) fn goes_on_with(&self, key: &str) -> Say {
        let now = self.clock.now_ms();
        let (known, turn) = {
            let state = lock(&self.state);
            let known = state.noted_ms != 0 && state.read_ms != 0 || now >= state.settle_until;
            let mut open = state.left_open(now).iter();
            let turn = open.find(|u| u.joined.iter().any(|k| k == key));
            (known, turn.map_or(key.to_string(), |u| u.key.clone()))
        };
        if self.carried(&turn) {
            Say::Done
        } else if known {
            Say::Act
        } else {
            self.kick();
            Say::Wait
        }
    }

    /// Whether the note that whoever took the turn `turn` up went by says the message `key` had
    /// joined it.
    pub(super) fn told_of_joining(&self, turn: &str, key: &str) -> bool {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let mut open = state.left_open(now).iter();
        open.any(|u| u.key == turn && u.joined.iter().any(|k| k == key))
    }

    /// The chat a turn in `session` works for: where it was asked for, when it carries on.
    pub(crate) fn asked_in(&self, session: &str) -> String {
        let id = session.strip_prefix("scheduled:");
        let task = id
            .filter(|id| id.starts_with(CARRY_ON))
            .and_then(|id| self.store.get_scheduled_task(id).ok().flatten());
        task.and_then(|t| t.body.created_by_session)
            .unwrap_or_else(|| session.to_string())
    }

    /// Whether another copy may have carried on the turn `key` of this one: it began long enough
    /// ago for the others to have called this copy gone since, or a restart cut it off.
    pub(super) fn may_be_carried(&self, key: &str) -> bool {
        let since = self.clock.now_ms().saturating_sub(NOTE_WINDOW);
        let turns = self.store.recent_turns(since, NOTE_TURNS);
        (turns.unwrap_or_default().iter()).any(|t| t.key == key && self.went_on_long(t))
    }

    fn went_on_long(&self, turn: &RecentTurn) -> bool {
        let now = self.clock.now_ms();
        turn.started_ms
            .is_none_or(|at| now.saturating_sub(at) >= SILENT)
            || (self.store.turn_attempt(&turn.key).ok().flatten()).is_none_or(|t| t.attempts > 1)
    }

    /// Whether a send from `session` may be one another copy makes too, as far as this one can
    /// tell without reading the notes again.
    pub(super) fn may_share_job(&self, session: &str) -> bool {
        let since = self.clock.now_ms().saturating_sub(NOTE_WINDOW);
        carries_on(session)
            || (self.store.recent_turns(since, NOTE_TURNS))
                .unwrap_or_default()
                .iter()
                .any(|t| t.state == "running" && self.went_on_long(t))
    }

    /// Whether another copy may be on the same job as a turn in `session`: this one carries on, or
    /// a turn here is one that another copy carried on.
    pub(super) fn shares_job(&self, session: &str) -> bool {
        if carries_on(session) {
            return true;
        }
        let theirs: Vec<String> = {
            let state = lock(&self.state);
            state.begun_there().into_iter().map(String::from).collect()
        };
        if theirs.is_empty() {
            return false;
        }
        let since = self.clock.now_ms().saturating_sub(NOTE_WINDOW);
        let turns = self.store.recent_turns(since, NOTE_TURNS);
        turns.unwrap_or_default().iter().any(|t| {
            let task = carries(&t.key);
            t.state == "running" && theirs.iter().any(|id| id.starts_with(&task))
        })
    }
}

fn task_for(id: String, name: &str, turn: Unfinished) -> ScheduledTask {
    let session = &turn.session;
    let prompt = format!(
        "Your copy on {name} took this up in session `{session}` and went quiet before it was \
         done. Finish it from here. This is what was asked:\n\n{}\n\nDo only what is still \
         undone. What that copy sent is listed with this turn: whoever is shown as sent to has \
         heard, so leave them out. Where someone may have heard, look in that chat first, and if \
         you can't tell, say in the message that it may be a repeat. Whatever else it did isn't \
         listed, so check before you repeat anything that can't be undone. Your open promises may \
         hold its plan. Then tell the person who asked how it stands with `send_message`: what you \
         answer here reaches nobody.",
        turn.asked
    );
    ScheduledTask {
        id,
        title: format!("Finish what your copy on {name} was doing"),
        prompt,
        schedule: format_iso8601_utc(turn.started_ms),
        next_run_ms: Some(turn.started_ms),
        last_run_ms: None,
        enabled: true,
        one_shot: true,
        target_sense: None,
        target_conversation_id: None,
        created_by_session: Some(turn.session),
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(turn.started_ms),
        trust: Some(turn.trust.as_str().into()),
        machine_id: None,
    }
}
