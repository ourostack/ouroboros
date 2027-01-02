//! Messages only one machine was given, finished by another once that one goes quiet.
//!
//! No copy holds them. Each tells in its note of those whose turns are open, and a copy that has
//! not heard that machine for [`SILENT`] takes them in and judges them like any work of another
//! machine ([`Copies::turn_of`]), saying so and listening once more before it begins. A machine
//! that was away for long enough to have been given up asks the same of the others before it goes
//! on ([`Copies::left_to_me`]). So either the one that took it over hears that it is back, or it
//! hears that the other is on it.

use super::*;

/// The host of this machine's chats, while it is there.
pub(super) type ChatHost = Box<dyn Fn() -> Option<Host> + Send + Sync>;

/// A copy whose last note got to the remote less than this ago can't have been given up: the others
/// count from when they heard it. The beat is for a push that takes a while to say it is done.
const MISSED: u64 = SILENT - BEAT;

/// When this copy may have been given up, and what the others could take from it then.
#[derive(Default)]
pub(super) struct Back {
    /// Its last note before it started.
    heard_ms: Option<u64>,
    /// When a note that lists each sense last got to the remote. The others also take over from a
    /// machine that is up and lost the sense.
    listed: HashMap<String, u64>,
    /// When it was last back from a silence of [`MISSED`] or more, or had a sense back after that.
    since_ms: u64,
    /// The messages its notes told of, and when last, for as long as an unanswered one is tried
    /// again. No copy can have taken over another.
    told: HashMap<String, u64>,
    /// Since when a message waits to hear of the others, when one last asked, and in which silence
    /// or return: the next one starts afresh.
    asked: Option<(Spell, u64, u64)>,
    kicked_ms: u64,
}

/// When the silence before it ended, and whether the copy is silent again.
type Spell = (u64, bool);

impl Back {
    /// The remote has this copy's note from `at_ms`, before its first since it started, which told
    /// of the messages `told`.
    pub(super) fn was_heard(&mut self, at_ms: u64, told: impl Iterator<Item = String>) {
        self.heard_ms = Some(at_ms);
        self.tells(told, at_ms);
    }

    pub(super) fn tells(&mut self, told: impl Iterator<Item = String>, now: u64) {
        self.told.extend(told.map(|key| (key, now)));
        self.told
            .retain(|_, at| now.saturating_sub(*at) < FORGOTTEN);
    }

    /// A note that lists `senses` reached the remote at `now`.
    pub(super) fn noted(&mut self, senses: &[String], now: u64) {
        for sense in senses {
            let before = self.listed.insert(sense.clone(), now).or(self.heard_ms);
            if before.is_some_and(|ms| now.saturating_sub(ms) >= MISSED) {
                self.since_ms = now;
            }
        }
    }
}

impl State {
    /// Whether a machine told of the message `key` as open.
    pub(super) fn is_left(&self, key: &str) -> bool {
        let mut notes = self.peers.values().map(|p| &p.note);
        notes.any(|n| n.unfinished.iter().any(|u| u.key == key))
    }

    /// Whether a copy answered the message `key`, which another told of as open. One that still tells
    /// of it doesn't know that its own answer arrived.
    pub(super) fn left_is_answered(&self, key: &str) -> bool {
        self.left_answered_by(key).next().is_some()
    }

    /// Whether the chat of a message [`Self::left_is_answered`] has all that copy had to say of it.
    /// After a word of its own, a refused message reads as answered before its refusal is told.
    pub(super) fn left_is_told(&self, key: &str) -> bool {
        let tells = format!("{}{}", answers(key), ouro_sense_host::host::TELLS);
        self.left_answered_by(key).any(|n| {
            let mut turns = n.turns.iter().filter(|t| answers(&t.key) == tells);
            turns.all(|t| t.state == "done" && t.went_out != Some(false))
        })
    }

    fn left_answered_by(&self, key: &str) -> impl Iterator<Item = &Note> {
        self.peers.values().map(|p| &p.note).filter(move |n| {
            let mut turns = n.turns.iter().filter(|t| answers(&t.key) == answers(key));
            let unsent = |t: &RecentTurn| t.went_out == Some(false);
            !n.unfinished.iter().any(|u| u.key == key)
                && (turns.clone().any(|t| t.state == "done" && !unsent(t))
                    || n.finished.iter().any(|k| k == key) && !turns.any(unsent))
        })
    }

    /// Whether a copy finished the message `key` for another machine.
    pub(super) fn is_finished(&self, key: &str) -> bool {
        let mut notes = self.peers.values().map(|p| &p.note);
        notes.any(|n| n.finished.iter().any(|k| k == key))
    }

    /// Whether another copy that is up is answering the message `key`, which it took over.
    pub(super) fn is_on_left(&self, key: &str, now: u64) -> bool {
        self.on_left(key, now).next().is_some()
    }

    fn on_left(&self, key: &str, now: u64) -> impl Iterator<Item = &Peer> {
        self.peers.values().filter(move |p| {
            if !p.alive(now) {
                return false;
            }
            let took = p.note.unfinished.iter().any(|u| u.key == key);
            // Or it is trying again after its first turn failed.
            // Or to tell the person that it was refused.
            let gets_on = p.trails.iter().any(|(on, t)| {
                let on = answers(on);
                on.strip_suffix(ouro_sense_host::host::TELLS).unwrap_or(on) == answers(key)
                    && now.saturating_sub(t.grew_ms.max(t.until_ms)) < SILENT
            });
            took && gets_on
        })
    }

    /// Whether this copy has heard the others since it may last have been given up for `sense`.
    /// `None` when they may not know for that long now that it has it.
    fn caught_up(&self, sense: &str, now: u64) -> Option<bool> {
        let last = self.back.listed.get(sense).copied();
        let last = last.or(self.back.heard_ms);
        // With no note to be found it was never heard, unless the notes weren't read yet.
        let Some(last) = last else {
            return Some(self.read_ms != 0);
        };
        if now.saturating_sub(last) >= MISSED {
            return None;
        }
        Some(self.read_ms >= self.back.since_ms)
    }
}

impl Copies {
    /// Tells of the messages open in `host`, and has it finish what others left.
    pub fn finish_through(&self, host: impl Fn() -> Option<Host> + Send + Sync + 'static) {
        let _ = self.host.set(Box::new(host));
    }

    /// What another copy is to finish should this machine go quiet now.
    pub(super) fn left_open(&self, now: u64) -> Vec<Unfinished> {
        let Some(host) = self.host.get().and_then(|host| host()) else {
            return Vec::new();
        };
        let open = host.unfinished(now.saturating_sub(NOTE_WINDOW));
        open.unwrap_or_else(|error| {
            self.log.emit(
                TelemetryEvent::new("copies", "open_messages_unread", Level::Error, now)
                    .attr("error", error.to_string()),
            );
            Vec::new()
        })
    }

    /// Takes in what the machines that went quiet, or lost the sense, had open.
    pub(super) fn take_up_left(&self) {
        let Some(host) = self.host.get().and_then(|host| host()) else {
            return;
        };
        let now = self.clock.now_ms();
        let left: Vec<(String, String, Unfinished)> = {
            let state = lock(&self.state);
            if state.unsure(now) {
                return;
            }
            let peers = state.peers.values();
            let left = peers.flat_map(|p| p.note.unfinished.iter().map(move |u| (p, u)));
            let left = left.filter(|(p, u)| {
                let sense = u.payload["sense_id"].as_str().unwrap_or_default();
                // Counted to the last look at the notes: without one, time passes here alone.
                // A note this copy found as it started may have got there long after it was written.
                let heard_ms = p.moved_ms.max(p.found_ms);
                let gone = state.read_ms.saturating_sub(heard_ms) >= SILENT;
                // One that went quiet longer ago may have been answered by a copy whose note no
                // longer says so.
                let lately = now.saturating_sub(p.note.at_ms) < NOTE_WINDOW;
                lately && (gone || !p.has_sense(sense)) && !state.left_is_answered(&u.key)
            });
            left.map(|(p, u)| {
                (
                    p.note.machine.clone(),
                    ouro_mind::prompt::neutralize_turn_context_tags(&p.note.name).into_owned(),
                    u.clone(),
                )
            })
            .collect()
        };
        for (machine, name, message) in left {
            let key = message.key.clone();
            if let Err(error) = host.finish_for(message, &machine, &name) {
                self.log.emit(
                    TelemetryEvent::new("copies", "message_not_taken_over", Level::Error, now)
                        .attr("key", key)
                        .attr("error", error),
                );
            }
        }
    }

    /// Has a note go out soon, also with no other copy up: one that starts later reads it.
    pub(super) fn tell_now(&self) {
        self.chat_news.store(true, Ordering::SeqCst);
        self.kick();
    }

    /// Whether this copy answers the message `key` it was given, or has taken over (`taken`).
    /// Out of reach of the others it goes on after [`SETTLE`]: late or twice, never lost.
    pub(super) fn left_to_me(&self, key: &str, taken: bool) -> Say {
        let now = self.clock.now_ms();
        let mut state = lock(&self.state);
        if state.left_is_answered(key) {
            return Say::Done;
        }
        // The machine it was given to leaves it to any that took it over. Of two that both did, the
        // first in line goes on.
        let own = place_in_line(&self.place.machine, key);
        let yields = state.on_left(key, now).any(|p| {
            let mut theirs = p.note.unfinished.iter();
            let took = theirs.any(|u| u.key == key && !u.payload["came_from"].is_null());
            took && (!taken || place_in_line(&p.note.machine, key) < own)
        });
        if yields {
            return Say::Wait;
        }
        // What its last note before it started told of is known once the notes kept here were read,
        // also with the remote out of reach.
        let looked = state.noted_ms != 0 || state.read_ms != 0 || state.blind_since.is_some();
        if !taken && looked && !state.back.told.contains_key(key) {
            return Say::Act;
        }
        let sense = key.split(':').next().unwrap_or_default();
        let caught_up = state.caught_up(sense, now);
        if caught_up == Some(true) || looked && !state.heard_within(now, FORGOTTEN) {
            return Say::Act;
        }
        let spell = (state.back.since_ms, caught_up.is_none());
        let asked = state.back.asked;
        let asked =
            asked.filter(|(of, _, last)| *of == spell && now.saturating_sub(*last) < MISSED);
        let since = asked.map_or(now, |(_, since, _)| since);
        state.back.asked = Some((spell, since, now));
        if now.saturating_sub(since) >= SETTLE {
            return Say::Act;
        }
        // Asked again for each word and each second; a note takes longer than that.
        let kick = now.saturating_sub(state.back.kicked_ms) >= 5_000;
        if kick {
            state.back.kicked_ms = now;
        }
        drop(state);
        if kick {
            self.tell_now();
        }
        Say::Wait
    }
}
