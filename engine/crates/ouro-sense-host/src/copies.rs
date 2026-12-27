//! Messages that reach the agent on more than one machine.
//!
//! Most senses deliver a message to one machine, and the copy of the agent there answers it.
//! A Teams or A2A retry can reach another machine. It checks for an answer, but never waits
//! for one: the other copies may never get the message.
//!
//! The senses in [`HEARD_BY_EVERY_COPY`] read an account that several machines can be signed in to,
//! so every copy hears the same message. Those are held here until this copy knows it is the one
//! to answer: at once when it is alone or first in line, later when the copies ahead of it stay
//! silent, never when another copy has answered.
//!
//! A message a machine was answering when its database was copied is held the same way: it is
//! that machine's while its sense is connected there, and moves here with the sense. So is one it
//! had failed to answer.

use super::*;
use ouro_arc::HEARD_BY_EVERY_COPY;

/// How often held messages are judged again.
const JUDGE_EVERY: Duration = Duration::from_secs(2);

/// How long an answer is held, at most, while a message newer than the question may be another
/// copy's answer to it.
const HELD_BACK: u64 = 180_000;

/// What to do about work every copy of the agent sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Say {
    Act,
    /// Another copy has it, or comes first: ask again shortly.
    Wait,
    /// Another copy did it.
    Done,
}

/// What a copy of the agent knows of its other copies.
pub trait Copies: Send + Sync {
    /// A sense connected here: the other copies are told at once.
    fn connected(&self) {}
    /// Whether no other copy is around, so there is nothing to ask.
    fn alone(&self) -> bool;
    /// A returning sense may still have told another copy to answer without it.
    fn alone_for(&self, _sense: &str) -> bool {
        self.alone()
    }
    /// Whether another copy did the work `key`.
    fn done(&self, key: &str) -> bool;
    /// Whether a repeat can be left unanswered: another copy's answer arrived, or it chose to
    /// give none. An answer that may be lost doesn't count.
    fn answered(&self, key: &str) -> bool {
        self.done(key)
    }
    /// Whether another copy gave an answer to the message `key`: `Done` when it did, `Wait` while
    /// its note can't be known yet, else `Act`.
    fn given(&self, key: &str) -> Say;
    /// Who does the work `key` in `chat`. Once it is `Act`, the other copies are told this one
    /// is on it. Only copies with `sense` connected come first. A message that came in on the
    /// machine `home` is that machine's while `sense` is connected there.
    fn say(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Say;
    /// Whether every other copy that is up has said since `since_ms` what it is on, and none is
    /// on the work `key`.
    fn nobody_on(&self, key: &str, since_ms: u64) -> bool;
}

/// Whether each message of this sense comes to one machine, whose copy answers it, though a retry
/// can bring it to another.
fn answers_where_it_lands(sense_id: &str) -> bool {
    matches!(sense_id, "teams" | "a2a")
}

impl Host {
    /// Tells this host about the agent's other copies.
    pub fn set_copies(&self, copies: Arc<dyn Copies>) {
        let _ = self.inner.copies.set(copies);
    }

    /// A retry needs no turn if a note already read settles this exact message. A replay
    /// of owed messages has its own check in `judge`: it can answer a whole chat.
    pub(super) fn answered_retry(&self, job: &Job) -> bool {
        // A card and a pause belong to one machine: no other copy can answer them for it.
        if !answers_where_it_lands(&job.sense_id)
            || owed::is_owed_replay(&job.key)
            || job.is_handed()
            || job.is_control()
            || job.answers_card()
        {
            return false;
        }
        let key = job.key.strip_prefix(side::BACK).unwrap_or(&job.key);
        self.inner.copies.get().is_some_and(|c| c.answered(key))
    }

    /// A reply can also answer newer messages that joined this turn.
    pub(super) fn answered_batch(&self, job: &Job) -> bool {
        if !self.answered_retry(job) {
            return false;
        }
        let chat = conv_key(&job.params.transport, &job.params.conversation_id);
        self.on_conv(&chat, |conv| {
            conv.turn.key == job.key && conv.turn.read().all(|other| self.answered_retry(other))
        }) == Some(true)
    }

    pub(super) fn complete_elsewhere(&self, key: &str) {
        if let Err(error) = self.inner.store.complete_turn(key) {
            self.alert("turn_recovery_failed", key, &error.to_string());
            return;
        }
        self.note_answer_elsewhere(key);
    }

    /// Keeps every message `job`'s turn read from counting as answered by this copy.
    fn mark_batch(&self, job: &Job) {
        let chat = conv_key(&job.params.transport, &job.params.conversation_id);
        let joined = self.on_conv(&chat, |conv| {
            let read = conv.turn.read();
            read.map(|other| other.key.clone()).collect::<Vec<_>>()
        });
        self.mark_peer_answer(&job.key);
        for key in joined.unwrap_or_default() {
            self.mark_peer_answer(&key);
        }
    }

    pub(super) fn mark_peer_answer(&self, key: &str) {
        if let Err(error) = self.inner.store.mark_answered_elsewhere(key, self.now()) {
            self.alert("owed_settle_failed", key, &error.to_string());
        }
    }

    fn note_answer_elsewhere(&self, key: &str) {
        self.emit(
            "answered_by_another_copy",
            Level::Info,
            &[("key", json!(key))],
        );
    }

    /// Admits a job now, or holds it while another copy may be the one to answer it.
    pub(super) fn enqueue(&self, mut job: Job) {
        // A late file holds up nobody: it comes in once it can be opened. A reconnect
        // meanwhile replays it, which needs no second reader.
        if job.is_late_file() && job.read().next().is_none() {
            job.burst = None;
            if lock(&self.inner.unheard).insert(job.key.clone()) {
                let host = self.clone();
                std::thread::spawn(move || {
                    let key = job.key.clone();
                    let mime = job.params.attachments.first().map(|a| a.mime.clone());
                    if host.wait_to_open(&mime.unwrap_or_default()) {
                        host.read_files(&job);
                        host.enqueue(job);
                    }
                    lock(&host.inner.unheard).remove(&key);
                });
            }
            return;
        }
        let held = self.inner.copies.get().filter(|copies| {
            job.came_from.is_some()
                || (HEARD_BY_EVERY_COPY.contains(&job.sense_id.as_str())
                    || owed::is_owed_replay(&job.key))
                    && (!copies.alone_for(&job.sense_id) || !lock(&self.inner.held).is_empty())
        });
        let Some(copies) = held else {
            return self.start(job);
        };
        let mut waiting = lock(&self.inner.held);
        if waiting.iter().any(|held| held.key == job.key) {
            return;
        }
        waiting.push(job);
        if waiting.len() == 1 {
            let (host, copies) = (self.clone(), Arc::clone(copies));
            std::thread::spawn(move || host.judge_held(copies.as_ref()));
        }
    }

    /// Judges the held messages in the order they came, until none is left.
    fn judge_held(&self, copies: &dyn Copies) {
        loop {
            let round: Vec<Job> = lock(&self.inner.held).clone();
            let mut chats_waiting = HashSet::new();
            for job in round {
                let chat = conv_key(&job.params.transport, &job.params.conversation_id);
                let say = if chats_waiting.contains(&chat) {
                    Say::Wait
                } else {
                    self.judge(copies, &job, &chat)
                };
                if say == Say::Wait {
                    chats_waiting.insert(chat);
                    continue;
                }
                if say == Say::Act {
                    self.start(job.clone());
                } else {
                    if answers_where_it_lands(&job.sense_id) {
                        self.mark_peer_answer(&job.key);
                    }
                    self.complete_elsewhere(&job.key);
                }
                lock(&self.inner.held).retain(|held| held.key != job.key);
            }
            // Checked and left under one lock, so a message held now starts its own round.
            if lock(&self.inner.held).is_empty() || self.inner.closed.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(JUDGE_EVERY);
        }
    }

    fn judge(&self, copies: &dyn Copies, job: &Job, chat: &str) -> Say {
        let p = &job.params;
        // What this copy failed to answer may have been answered by another one since.
        let since = self.now().saturating_sub(owed::OWED_WINDOW_MS);
        let owed = self
            .inner
            .store
            .owed_in_chat(&p.transport, &p.conversation_id, since);
        if let Ok(mut owed) = owed {
            owed.retain(|m| {
                let done = match answers_where_it_lands(&job.sense_id) {
                    true => copies.answered(&m.inbound_key),
                    false => copies.done(&m.inbound_key),
                };
                if done {
                    let _ = self.inner.store.settle_owed(&m.inbound_key, self.now());
                }
                !done
            });
            if owed::is_owed_replay(&job.key) && owed.is_empty() {
                return Say::Done;
            }
        }
        copies.say(&job.key, chat, &job.sense_id, job.came_from.as_deref())
    }

    /// Whether the unconfirmed answer `key` may be sent again: not once another copy has answered
    /// its message, which settles it.
    pub(super) fn may_resend(&self, key: &str) -> Say {
        self.may_resend_attempt(key, None)
    }

    pub(super) fn may_resend_attempt(&self, key: &str, attempt: Option<u32>) -> Say {
        let turn = key.strip_prefix("out:").and_then(|k| {
            let k = k.strip_suffix(":whole").unwrap_or(k);
            Some(k.rsplit_once(':')?.0)
        });
        let (Some(turn), Some(copies)) = (turn, self.inner.copies.get()) else {
            return Say::Act;
        };
        let say = copies.given(turn);
        if say == Say::Done {
            let store = &self.inner.store;
            if let Some(attempt) = attempt {
                if !matches!(store.expire_attempt(key, attempt, self.now()), Ok(true)) {
                    return Say::Wait;
                }
            } else {
                let _ = store.quarantine_side_effect(key, self.now());
            }
            let _ = store.settle_owed(turn, self.now());
            self.note_answer_elsewhere(turn);
        }
        say
    }

    /// Whether another copy answered `job` while this one worked on it, asked just before the
    /// answer goes out. Only that copy's word on this very message settles it. A newer message
    /// from the agent in the chat may be the answer, sent moments ago, or something else: the
    /// answer is held until the others have said, and no longer than [`HELD_BACK`]. A wrong guess
    /// makes an answer late or double, never lost.
    pub(super) fn answered_elsewhere(&self, job: &Job) -> bool {
        if self.answered_batch(job) {
            self.mark_batch(job);
            self.note_answer_elsewhere(&job.key);
            return true;
        }
        let Some(copies) = self.inner.copies.get().filter(|copies| {
            HEARD_BY_EVERY_COPY.contains(&job.sense_id.as_str())
                && !owed::is_owed_replay(&job.key)
                && !copies.alone()
        }) else {
            return false;
        };
        let p = &job.params;
        let own = self.inner.store.last_sent(&p.conversation_id, p.sent_at);
        let after = p.sent_at.max(own.ok().flatten().unwrap_or(0));
        let began = self.now();
        loop {
            if copies.done(&job.key) {
                self.note_answer_elsewhere(&job.key);
                return true;
            }
            if self.now().saturating_sub(began) >= HELD_BACK
                || self.inner.closed.load(Ordering::SeqCst)
                || copies.nobody_on(&job.key, began)
                || !self.answered_in_chat(&job.sense_id, &p.conversation_id, after)
            {
                return false;
            }
            std::thread::sleep(JUDGE_EVERY);
        }
    }

    /// Whether the chat shows a message from the agent after `after_ms`; `false` when the sense
    /// can't tell.
    fn answered_in_chat(&self, sense_id: &str, conversation_id: &str, after_ms: u64) -> bool {
        let Ok(link) = self.link_for(sense_id) else {
            return false;
        };
        let asked = json!({ "conversation_id": conversation_id, "after_ms": after_ms });
        link.request(method::ANSWERED, &asked, PROBE_TIMEOUT)
            .is_ok_and(|v| v["answered"] == json!(true))
    }
}
