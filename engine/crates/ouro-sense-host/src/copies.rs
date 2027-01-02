//! Messages that reach the agent on more than one machine.
//!
//! Most senses deliver a message to one machine, and the copy of the agent there answers it. The
//! senses in [`HEARD_BY_EVERY_COPY`] read an account that several machines can be signed in to,
//! so every copy hears the same message. Those are held here until this copy knows it is the one
//! to answer: at once when it is alone or first in line, later when the copies ahead of it stay
//! silent, never when another copy has answered.
//!
//! A message a machine was answering when its database was copied is held the same way: it is
//! that machine's while its sense is connected there, and moves here with the sense. So is one it
//! had failed to answer. A line another session handed over may have moved like that too, so each
//! copy asks about it again just before it goes out.

use super::*;
use ouro_arc::HEARD_BY_EVERY_COPY;

/// How often held messages are judged again.
const JUDGE_EVERY: Duration = Duration::from_secs(2);

/// How often a chat that got a place asks whether the other copies have been told.
const TAKE_EVERY: Duration = Duration::from_millis(100);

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

/// Why a sense may not be connected here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The computer with this name has the channel.
    Has(String),
    /// This computer was away, and can't tell yet whether another took the channel.
    Unsure,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Has(name) => write!(f, "{name} has this channel now"),
            Self::Unsure => write!(
                f,
                "this computer was away, and can't tell yet whether another has this channel now"
            ),
        }
    }
}

/// What a copy of the agent knows of its other copies.
pub trait Copies: Send + Sync {
    /// Why `sense` takes no messages here and sends none, when it doesn't.
    fn refuses(&self, _sense: &str) -> Option<Refusal> {
        None
    }
    /// A sense connected here: the other copies are told at once.
    fn connected(&self) {}
    /// A chat turn settled, including its delivery receipts.
    fn chat_changed(&self) {}
    /// Whether no other copy is around, so there is nothing to ask.
    fn alone(&self) -> bool;
    /// A returning sense may still have told another copy to answer without it.
    fn alone_for(&self, _sense: &str) -> bool {
        self.alone()
    }
    /// Whether another copy settled the message `key` of `sense`.
    fn done(&self, key: &str, sense: &str) -> bool;
    /// Whether another copy itself gave the message `key` of `sense`, which is owed here, its
    /// answer. This copy's own answer doesn't count, though a database copied from here has it or
    /// the other copy settled the message because of it.
    fn answered_there(&self, key: &str, sense: &str) -> bool {
        self.done(key, sense)
    }
    /// Whether another copy gave an answer to the message `key`: `Done` when it did, `Wait` while
    /// its note can't be known yet, else `Act`.
    fn given(&self, key: &str) -> Say;
    /// Who does the work `key` in `chat`. Once it is `Act`, the other copies are told this one
    /// is on it. Only copies with `sense` connected come first. A message that came in on the
    /// machine `home` is that machine's while `sense` is connected there.
    fn say(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Say;
    /// The same for a message this copy was given before and may have let go of since: another copy
    /// may have it now.
    fn say_again(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Say {
        self.say(key, chat, sense, home)
    }
    /// Whether the work `key`, which waited here for a place, starts now that it has one. `None`
    /// while the other copies are being told: ask again at once.
    fn take(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Option<Say> {
        Some(self.say_again(key, chat, sense, home))
    }
    /// The work `key` waits here for a place, so any copy with room may do it. Called with the
    /// host's chats locked, so it must not call the host.
    fn let_go(&self, _key: &str) {}
    /// Whether the line `key`, which another session handed to a chat at `handed_ms`, still goes
    /// out from here: `Done` once another copy settled it (sent, if [`Self::given`] says so too),
    /// `Wait` while one may have and this one can't know yet.
    fn line(&self, _key: &str, _handed_ms: u64) -> Say {
        Say::Act
    }
    /// Whether every other copy that is up has said since `since_ms` what it is on, and none is
    /// on the work `key`.
    fn nobody_on(&self, key: &str, since_ms: u64) -> bool;
    /// Whether other copies have answered all the messages `keys` of `sense`. Their notes are read first, for
    /// a few seconds at most, when this copy has been out of touch with them. They are too when
    /// another copy may have one of the messages (it was `cut_off` here, a note tells of it, or a
    /// copy with `sense` fell silent within the hour and may have taken it in unsaid),
    /// unless this is only about showing `more` of a message the person can already see.
    fn answered(
        self: Arc<Self>,
        _keys: &[String],
        _sense: &str,
        _cut_off: bool,
        _more: bool,
    ) -> bool {
        false
    }
    /// Which of the messages `keys` of `sense`, which are owed here, other copies have answered.
    /// Their notes are read first, for a few seconds at most, if those last read don't say it of all.
    fn answered_of(self: Arc<Self>, _keys: &[String], _sense: &str) -> Vec<String> {
        Vec::new()
    }
    /// The same while a turn here answers those messages, before it shows the person anything. The
    /// notes aren't read first when it would only show `more` of a message they already see.
    fn answered_of_shown(
        self: Arc<Self>,
        _keys: &[String],
        _sense: &str,
        _more: bool,
    ) -> Vec<String> {
        Vec::new()
    }
    /// Whether another copy that is up, with `sense` connected, is on any of the messages `keys`,
    /// by the notes last read.
    fn answering(&self, _keys: &[String], _sense: &str) -> bool {
        false
    }
    /// Has the others told now that the messages `keys` are done, if `cut_off` or another copy has
    /// had one of them too: it may be about to answer it.
    fn tell(self: Arc<Self>, _keys: &[String], _cut_off: bool) {}
}

/// The messages a turn answers. Another machine's answer makes the turn's a second one when it is
/// to one of `any_of`, if there are any, and to each of `all_of`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Answering {
    pub any_of: Vec<String>,
    pub all_of: Vec<String>,
}

impl Answering {
    pub fn is_settled(&self, answered: impl Fn(&str) -> bool) -> bool {
        let answered = |key: &String| answered(key);
        (self.any_of.is_empty() && !self.all_of.is_empty() || self.any_of.iter().any(answered))
            && self.all_of.iter().all(answered)
    }
}

impl Job {
    /// Whether every copy that is up gets it. What a session here brought is only here.
    fn is_heard_by_all(&self) -> bool {
        HEARD_BY_EVERY_COPY.contains(&self.sense_id.as_str()) && !self.is_news()
    }

    /// Whether another copy may do it instead.
    fn is_shared(&self) -> bool {
        self.came_from.is_some() || self.is_heard_by_all() || owed::is_owed_replay(&self.key)
    }
}

impl Host {
    /// Tells this host about the agent's other copies.
    pub fn set_copies(&self, copies: Arc<dyn Copies>) {
        let _ = self.inner.copies.set(copies);
    }

    /// Why `sense` may not be connected here, when it may not.
    pub fn refuses(&self, sense: &str) -> Option<Refusal> {
        self.inner.copies.get()?.refuses(sense)
    }

    /// Whether `sense` is turned away, which is logged once for each reason.
    pub(super) fn turned_away(&self, sense: &str) -> Option<Refusal> {
        let why = self.refuses(sense);
        let mut told = lock(&self.inner.turned_away);
        let Some(why) = why else {
            told.remove(sense);
            return None;
        };
        if told.insert(sense.into(), why.clone()).as_ref() != Some(&why) {
            drop(told);
            self.emit(
                "turned_away",
                Level::Info,
                &[("sense_id", json!(sense)), ("why", json!(why.to_string()))],
            );
        }
        // Nothing is wrong with it, so nobody needs to bring it back.
        lock(&self.inner.silent).remove(sense);
        Some(why)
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
                || (job.is_heard_by_all() || owed::is_owed_replay(&job.key))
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
            self.start_judging(copies);
        }
        self.inner.looks.held_one();
    }

    /// Called with the held messages locked, so nobody finds one that no thread looks at.
    fn start_judging(&self, copies: &Arc<dyn Copies>) {
        let (host, copies) = (self.clone(), Arc::clone(copies));
        let looking = self.inner.looks.join(Looker::Held);
        std::thread::spawn(move || host.judge_held(copies.as_ref(), &looking));
    }

    /// Judges the held messages in the order they came, until none is left.
    fn judge_held(&self, copies: &dyn Copies, looking: &Looking) {
        loop {
            let look = looking.begin();
            let round: Vec<Job> = lock(&self.inner.held).clone();
            let mut chats_waiting = HashSet::new();
            let mut answered = HashSet::new();
            for job in round {
                let chat = conv_key(&job.params.transport, &job.params.conversation_id);
                let mut say = if chats_waiting.contains(&chat) {
                    Say::Wait
                } else {
                    self.judge(copies, &job, &chat)
                };
                if say == Say::Done && !self.confirm_reminder(&job, copies.given(&job.key)) {
                    // Its own turn records that later, without holding up the chat.
                    say = Say::Act;
                }
                // Unsaved, it is asked about again.
                if say == Say::Done && !self.settle_elsewhere(std::slice::from_ref(&job.key)) {
                    say = Say::Wait;
                }
                if say == Say::Wait {
                    chats_waiting.insert(chat);
                    continue;
                }
                if say == Say::Act {
                    self.start(Job {
                        ask_again: false,
                        ..job.clone()
                    });
                } else {
                    self.leave_to_other(&job.key);
                    answered.insert(job.sense_id.clone());
                }
                // A reconnect may have planned to bring it back in too.
                lock(&self.inner.returning).settled(&job.key);
                // Its chat may have put it back here already, as one held since.
                lock(&self.inner.held).retain(|held| held.key != job.key || held.at != job.at);
            }
            // Checked and left under one lock, so a message held now starts its own round.
            let over =
                lock(&self.inner.held).is_empty() || self.inner.closed.load(Ordering::SeqCst);
            // What their chats owed waited for a turn on them, and none comes.
            for sense in answered {
                self.replay_owed(&sense);
            }
            if over {
                return;
            }
            looking.end(look);
            std::thread::sleep(JUDGE_EVERY);
        }
    }

    /// Records that the person has the reminder `job` hands over, once `given` says it was sent.
    /// Whether that is recorded, or there was nothing to record.
    pub(super) fn confirm_reminder(&self, job: &Job, given: Say) -> bool {
        let Some(handed) = relay::Handed::of(&job.params)
            .filter(|h| given == Say::Done && h.from.starts_with("scheduled:"))
        else {
            return true;
        };
        let receipt = match self.inner.store.get_side_effect(handed.key) {
            Ok(row) => row.and_then(|row| row.receipt),
            Err(error) => {
                self.alert("relay_receipt_failed", &job.key, &error.to_string());
                return false;
            }
        };
        let submission = receipt
            .as_ref()
            .and_then(|receipt| receipt["external_message_id"].as_str())
            .filter(|_| job.params.transport == "a2a")
            .and_then(ouro_sense_sdk::A2aSubmission::from_receipt)
            .map(|(submission, _)| submission)
            .or(job.handoff_submission);
        self.confirm_reminder_as(
            job,
            given,
            submission == Some(ouro_sense_sdk::A2aSubmission::Relay),
        )
    }

    pub(super) fn confirm_reminder_as(&self, job: &Job, given: Say, submitted: bool) -> bool {
        let handed = relay::Handed::of(&job.params);
        if given != Say::Done || !handed.is_some_and(|h| h.from.starts_with("scheduled:")) {
            return true;
        }
        let recorded = if submitted {
            self.inner
                .store
                .record_relay_submission(&job.key, self.now())
        } else {
            self.inner.store.confirm_relay(&job.key, self.now())
        };
        if let Err(error) = &recorded {
            self.alert("relay_receipt_failed", &job.key, &error.to_string());
        }
        recorded.is_ok()
    }

    fn judge(&self, copies: &dyn Copies, job: &Job, chat: &str) -> Say {
        let say = if self.owed_elsewhere(copies, job) {
            Say::Done
        } else {
            let home = job.came_from.as_deref();
            if job.ask_again {
                copies.say_again(&job.key, chat, &job.sense_id, home)
            } else {
                copies.say(&job.key, chat, &job.sense_id, home)
            }
        };
        self.preserve_approval_decision(&job.key, say)
    }

    fn preserve_approval_decision(&self, key: &str, say: Say) -> Say {
        if say != Say::Done {
            return say;
        }
        match self.decisions().decided(ouro_arc::answers(key)) {
            Ok(Some(Decided::Approval(_))) => Say::Act,
            Ok(_) => Say::Done,
            Err(e) => {
                self.decision_store_failed("copy_replay", &e);
                Say::Wait
            }
        }
    }

    fn leave_to_other(&self, key: &str) {
        let _ = self.inner.store.complete_turn(key);
        self.say_answered(key);
    }

    /// Settles what another copy answered of the owed messages in `job`'s chat, and tells whether
    /// that leaves `job` nothing to answer.
    fn owed_elsewhere(&self, copies: &dyn Copies, job: &Job) -> bool {
        let p = &job.params;
        // What this copy failed to answer may have been answered by another one since.
        let since = self.now().saturating_sub(owed::OWED_WINDOW_MS);
        let owed = self
            .inner
            .store
            .owed_in_chat(&p.transport, &p.conversation_id, since);
        owed.is_ok_and(|mut owed| {
            owed.retain(|m| {
                let done = copies.answered_there(&m.inbound_key, &job.sense_id)
                    && self.preserve_approval_decision(&m.inbound_key, Say::Done) == Say::Done;
                if done {
                    self.settle_elsewhere(std::slice::from_ref(&m.inbound_key));
                }
                !done
            });
            owed::is_owed_replay(&job.key) && owed.is_empty()
        })
    }

    /// Lets the other copies have `jobs`, which wait here for a place; this one asks again before
    /// it starts them. Called with the chats locked, so none starts in between.
    pub(super) fn let_go<'a>(&self, jobs: impl IntoIterator<Item = &'a mut Job>) {
        let Some(copies) = self.inner.copies.get() else {
            return;
        };
        for job in jobs.into_iter().filter(|job| job.is_shared()) {
            job.ask_again = !job.is_handed();
            copies.let_go(&job.key);
        }
    }

    /// Asks the other copies about the messages of the chat `ck`, which just got a place, that
    /// waited or were tried before. One another copy answered is over, and one another copy is on
    /// is held again with what came after it. Returns the chat and message that go on: the next
    /// chat's when nothing is left of this one.
    pub(super) fn take_up(&self, mut ck: String, mut first: Job) -> Option<(String, Job)> {
        let Some(copies) = self.inner.copies.get() else {
            return Some((ck, first));
        };
        loop {
            let asked = {
                let mut convs = lock(&self.inner.convs);
                let Some(conv) = convs.running.get_mut(&ck) else {
                    return Some((ck, first));
                };
                first = conv.turn.opening.clone();
                conv.jobs()
                    .find(|job| job.ask_again && job.is_shared())
                    .cloned()
            };
            let Some(job) = asked else {
                return Some((ck, first));
            };
            let mut say = self.may_take(copies.as_ref(), &job, &ck);
            // Unsaved, it is asked about again.
            if say == Say::Done && !self.settle_elsewhere(std::slice::from_ref(&job.key)) {
                say = Say::Wait;
            }
            if say == Say::Act {
                if let Some(conv) = lock(&self.inner.convs).running.get_mut(&ck) {
                    for taken in conv.jobs().filter(|j| j.key == job.key) {
                        taken.ask_again = false;
                    }
                }
                continue;
            }
            if say == Say::Done {
                self.leave_to_other(&job.key);
                lock(&self.inner.returning).settled(&job.key);
            }
            let left = self.hand_back(copies, ck, first, &job.key, say);
            if say == Say::Done {
                // What the chat owed may have waited for a turn on this one, and none comes.
                self.replay_owed(&job.sense_id);
            }
            (ck, first) = left?;
        }
    }

    fn may_take(&self, copies: &dyn Copies, job: &Job, chat: &str) -> Say {
        // What is owed here isn't settled by this copy's own answer, which a copied database has too.
        let over = || match owed::is_owed_replay(&job.key) {
            true => copies.answered_there(&job.key, &job.sense_id),
            false => copies.done(&job.key, &job.sense_id),
        };
        if self.owed_elsewhere(copies, job) || over() {
            return self.preserve_approval_decision(&job.key, Say::Done);
        }
        if job.came_from.is_none() && copies.alone_for(&job.sense_id) {
            return Say::Act;
        }
        let looking = self.inner.looks.join(Looker::Chat(chat.into()));
        loop {
            let look = looking.begin();
            let home = job.came_from.as_deref();
            if let Some(say) = copies.take(&job.key, chat, &job.sense_id, home) {
                return self.preserve_approval_decision(&job.key, say);
            }
            if self.inner.closed.load(Ordering::SeqCst) {
                return Say::Wait;
            }
            looking.end(look);
            std::thread::sleep(TAKE_EVERY);
        }
    }

    /// Takes `key` out of the running chat `ck`, whose turn hasn't begun: for good when it is
    /// `Done`, else back to the held ones, with the shared messages after it. Returns what holds
    /// the place now.
    fn hand_back(
        &self,
        copies: &Arc<dyn Copies>,
        ck: String,
        first: Job,
        key: &str,
        say: Say,
    ) -> Option<(String, Job)> {
        let now = self.now();
        let mut wakes = Vec::new();
        let _settling = self.inner.looks.join(Looker::Settles(key.into()));
        // In the order `load` takes them, so each message is always counted somewhere.
        let mut held = lock(&self.inner.held);
        let mut convs = lock(&self.inner.convs);
        let Some(conv) = convs.running.get_mut(&ck) else {
            return Some((ck, first));
        };
        let mut after = false;
        let (mut out, left) = conv.take_out(&ck, now, |job| {
            after |= job.key == key;
            job.key == key || say == Say::Wait && after && job.is_shared() && !job.is_handed()
        });
        if !left || !conv.turn.opening.is_handed() {
            wakes = std::mem::take(&mut conv.left_out);
        }
        let going_on = if left {
            let first = conv.turn.opening.clone();
            Some((ck.clone(), first))
        } else {
            convs.running.remove(&ck);
            convs.next(now)
        };
        let keys: Vec<String> = out.iter().map(|job| job.key.clone()).collect();
        if say == Say::Wait {
            self.let_go(&mut out);
            for job in &mut out {
                job.at = Instant::now();
            }
            if held.is_empty() {
                self.start_judging(copies);
            }
            held.splice(0..0, out);
            self.inner.looks.held_one();
            // Free to come in again before anyone can see it held.
            let mut active = lock(&self.inner.active_keys);
            active.retain(|key| !keys.contains(key));
        }
        // While the chat is still held, so one that comes in again at once stays listed.
        self.not_asked_here(&ck, &keys);
        drop(convs);
        drop(held);
        for wake in wakes {
            self.flush_left_out(wake);
        }
        if say == Say::Wait {
            self.forget_finished_direct_answers();
            self.no_longer_queued(keys.len());
        } else {
            keys.iter().for_each(|key| self.release(key));
        }
        going_on
    }

    /// Drops from `owed` what other copies have answered, however its turn ended here, and settles
    /// it.
    pub(super) fn drop_answered_elsewhere(&self, owed: &mut Vec<OwedMessage>) {
        let Some(copies) = self.inner.copies.get() else {
            return;
        };
        let sense_of = |m: &OwedMessage| m.payload["sense_id"].as_str().map(str::to_string);
        let senses: HashSet<String> = owed.iter().filter_map(sense_of).collect();
        for sense in senses {
            let of_it = owed.iter().filter(|m| sense_of(m).as_ref() == Some(&sense));
            let keys: Vec<String> = of_it.map(|m| m.inbound_key.clone()).collect();
            let mut answered = Arc::clone(copies).answered_of(&keys, &sense);
            answered.retain(|key| self.leaves_nothing(key));
            if answered.is_empty() {
                continue;
            }
            self.settle_elsewhere(&answered);
            answered.iter().for_each(|key| self.say_answered(key));
            owed.retain(|m| !answered.contains(&m.inbound_key));
        }
    }

    /// Whether `job` came in through a sense that only one machine has at a time. Another copy can
    /// still have answered it, while this machine was away.
    fn comes_to_one_copy(job: &Job) -> bool {
        !HEARD_BY_EVERY_COPY.contains(&job.sense_id.as_str())
            && !job.is_handed()
            && !owed::is_owed_replay(&job.key)
    }

    /// Whether `job` answers what is owed in a chat of such a sense.
    fn is_owed_of_one_copy(job: &Job) -> bool {
        !HEARD_BY_EVERY_COPY.contains(&job.sense_id.as_str()) && owed::is_owed_replay(&job.key)
    }

    /// Whether `job` was cut off here and answered by another copy since. Asked before it runs
    /// again, and settles it.
    pub(super) fn answered_while_away(&self, job: &Job) -> bool {
        let Some(copies) = self.inner.copies.get() else {
            return false;
        };
        if self.refused_was_answered(job, false)
            && self.settle_elsewhere(std::slice::from_ref(&job.key))
        {
            self.leave_to_other(&job.key);
            return true;
        }
        let answered = Self::comes_to_one_copy(job)
            && job.is_cut_off()
            && self.leaves_nothing(&job.key)
            && Arc::clone(copies).answered(
                std::slice::from_ref(&job.key),
                &job.sense_id,
                true,
                false,
            )
            // Unsaved, it runs, and is asked about again before it shows anything.
            && self.settle_elsewhere(std::slice::from_ref(&job.key));
        if answered {
            self.leave_to_other(&job.key);
        }
        answered
    }

    /// Whether `job` is to tell a chat of a refusal, and other copies have answered every message
    /// that was refused. This copy's own word on them settled none there. What is told after an
    /// approval always goes: the approved thing ran here, and only that turn says how it went.
    fn refused_was_answered(&self, job: &Job, more: bool) -> bool {
        let Some(copies) = self.inner.copies.get().filter(|_| {
            !HEARD_BY_EVERY_COPY.contains(&job.sense_id.as_str())
                && self.leaves_nothing(job.key.strip_suffix(TELLS).unwrap_or(&job.key))
        }) else {
            return false;
        };
        let refused = job.refused_messages();
        if refused.is_empty() {
            return false;
        }
        let known = more || copies.alone();
        let answered = match known {
            true => Arc::clone(copies).answered_of_shown(&refused, &job.sense_id, true),
            false => Arc::clone(copies).answered_of(&refused, &job.sense_id),
        };
        answered.len() == refused.len()
    }

    /// Records that another copy answered the messages `keys`, whatever became of them here.
    /// Earlier ones stay owed: only this copy may have those. Whether it could.
    pub(super) fn settle_elsewhere(&self, keys: &[String]) -> bool {
        let saved = self.inner.store.settle_elsewhere(keys, self.now()).is_ok();
        if saved {
            keys.iter().for_each(|key| self.heard_elsewhere(key));
        }
        saved
    }

    /// Whether another copy's answer to the message `key` leaves nothing to do for it here. Not
    /// when it approved something: that runs here, and its turn says how it went.
    fn leaves_nothing(&self, key: &str) -> bool {
        self.preserve_approval_decision(key, Say::Done) == Say::Done
    }

    /// Whether [`Self::settle_elsewhere`] recorded the message `key`.
    pub(super) fn settled_elsewhere(&self, key: &str) -> bool {
        self.inner.store.settled_elsewhere(key).unwrap_or(false)
    }

    /// Whether another copy answered all that the turn of `job` answers, asked before each thing
    /// the turn shows the person: it can have happened while this machine slept, was offline or
    /// worked on it. `more` is that the person already sees the start of it. A message no other
    /// copy answered keeps the answer. Once it is so, the turn is stopped.
    ///
    /// A turn on owed messages is stopped as soon as one of them is answered: its one reply would
    /// answer that one again. The others stay owed, and the next such turn is shown those alone.
    pub(super) fn answered_meanwhile(&self, job: &Job, more: bool) -> bool {
        let Some(copies) = self.inner.copies.get() else {
            return false;
        };
        if job.tells_refused() {
            let ck = conv_key(&job.params.transport, &job.params.conversation_id);
            if self.was_answered(&ck, &job.key) {
                return true;
            }
            // One that joined it still waits for what it says.
            let stopped = self.refused_was_answered(job, more)
                && self.stop_answered(job, |now| now.len() == 1);
            if stopped {
                self.say_answered(&job.key);
            }
            return stopped;
        }
        let on_owed = Self::is_owed_of_one_copy(job);
        if !on_owed && !Self::comes_to_one_copy(job) {
            return false;
        }
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        if self.was_answered(&ck, &job.key) {
            return true;
        }
        let keys = self.keys_of(job);
        let answered = |keys: &[String], cut_off| {
            Arc::clone(copies).answered(keys, &job.sense_id, cut_off, more)
        };
        let mut settled = Vec::new();
        if on_owed {
            let shown = self.shown_owed(job);
            settled = Arc::clone(copies).answered_of_shown(&shown, &job.sense_id, more);
            settled.retain(|key| self.leaves_nothing(key));
            // What it read on the way is in its reply too, and may be only here.
            let read = &keys[1..];
            if settled.is_empty() || !read.is_empty() && !answered(read, false) {
                return false;
            }
            if !self.leaves_nothing(&job.key) {
                return false;
            }
            settled.extend_from_slice(read);
        } else if !answered(&keys, job.is_cut_off()) || !self.leaves_nothing(&job.key) {
            return false;
        }
        if !self.stop_answered(job, |now| now == keys) {
            return false;
        }
        if on_owed {
            // Unsaved, they are asked about again before the next turn on what is owed.
            self.settle_elsewhere(&settled);
        }
        self.say_answered(&job.key);
        true
    }

    /// Stops the turn of `job`, which another copy answered, if `all` still holds of the messages
    /// it answers.
    fn stop_answered(&self, job: &Job, all: impl Fn(&[String]) -> bool) -> bool {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let mut convs = lock(&self.inner.convs);
        let Some(conv) = convs
            .running
            .get_mut(&ck)
            .filter(|conv| conv.turn.key == job.key)
        else {
            return false;
        };
        if !all(&conv.turn.keys()) {
            return false;
        }
        conv.turn.answered_elsewhere = true;
        if let Some(mailbox) = &conv.turn.mailbox {
            mailbox.token.cancel();
        }
        true
    }

    /// The machine that posts for the turn that `token` belongs to didn't, because it had itself
    /// answered the messages `answered` in this chat. The turn stops as it does when this machine
    /// finds that out ([`Self::answered_meanwhile`]), unless it has read another one since.
    pub fn turn_was_answered(
        &self,
        token: &CancelToken,
        sense: &str,
        conversation: &str,
        answered: &[String],
    ) {
        let Some(job) = self.turn_in(token, sense, conversation) else {
            return;
        };
        let on_owed = Self::is_owed_of_one_copy(&job);
        if on_owed {
            // That one's notes may not be here yet, and these aren't asked about again.
            self.settle_elsewhere(answered);
        }
        // A turn on owed messages has a key of its own, which names no message.
        let own = usize::from(on_owed);
        if self.stop_answered(&job, |now| {
            now[own..].iter().all(|key| answered.contains(key))
        }) {
            self.say_answered(&job.key);
        }
    }

    /// Whether `messages`, which the turn of `job` was shown and left without a word, were left so
    /// by its choice: it may have stopped because another copy had answered one of them.
    pub(super) fn chose_silence(&self, job: &Job, messages: &[String]) -> bool {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        !self.was_answered(&ck, &job.key) && !messages.iter().any(|key| self.settled_elsewhere(key))
    }

    /// Ends the turn of `job`, which [`Self::answered_meanwhile`] stopped. Whether it is finished:
    /// a turn on owed messages isn't while its own is still owed, and is tried again.
    pub(super) fn settle_stopped(&self, job: &Job) -> bool {
        if owed::is_owed_replay(&job.key) && !self.settled_elsewhere(ouro_arc::answers(&job.key)) {
            return false;
        }
        self.settle_elsewhere(&self.keys_of(job))
    }

    /// Keeps which owed messages the running turn of `job` is shown.
    pub(super) fn keep_shown(&self, job: &Job, owed: &[OwedMessage]) {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let mut convs = lock(&self.inner.convs);
        if let Some(conv) = convs
            .running
            .get_mut(&ck)
            .filter(|conv| conv.turn.key == job.key)
        {
            conv.turn.owed = owed.iter().map(|m| m.inbound_key.clone()).collect();
        }
    }

    pub(super) fn shown_owed(&self, job: &Job) -> Vec<String> {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let convs = lock(&self.inner.convs);
        let conv = convs
            .running
            .get(&ck)
            .filter(|conv| conv.turn.key == job.key);
        conv.map_or_else(Vec::new, |conv| conv.turn.owed.clone())
    }

    /// The messages that the running turn of `job` answers.
    pub(super) fn keys_of(&self, job: &Job) -> Vec<String> {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        lock(&self.inner.convs)
            .running
            .get_mut(&ck)
            .filter(|conv| conv.turn.key == job.key)
            .map_or_else(|| vec![job.key.clone()], |conv| conv.turn.keys())
    }

    /// Whether another copy is at work on what the turn of `job` answers too. Then this one shows
    /// its answer only once it is whole, so the person never sees the start of one that is then
    /// dropped.
    pub(super) fn answered_in_parallel(&self, job: &Job) -> bool {
        let keys = if Self::is_owed_of_one_copy(job) {
            self.shown_owed(job)
        } else if Self::comes_to_one_copy(job) {
            self.keys_of(job)
        } else {
            return false;
        };
        (self.inner.copies.get()).is_some_and(|copies| copies.answering(&keys, &job.sense_id))
    }

    /// Whether [`Host::answered_meanwhile`] found the running turn `key` answered.
    pub(super) fn was_answered(&self, ck: &str, key: &str) -> bool {
        lock(&self.inner.convs)
            .running
            .get(ck)
            .is_some_and(|conv| conv.turn.key == key && conv.turn.answered_elsewhere)
    }

    /// Whether the turn that `token` belongs to answers this chat, and another copy has answered
    /// it: then what the turn is about to write there would be a second answer.
    pub fn turn_answered_elsewhere(
        &self,
        token: &CancelToken,
        sense: &str,
        conversation: &str,
    ) -> bool {
        self.turn_in(token, sense, conversation)
            .is_some_and(|job| self.answered_meanwhile(&job, false))
    }

    /// The messages which the turn that `token` belongs to answers in this chat, for the machine
    /// that posts for it. `None` when it answers none there that only one machine hears.
    pub fn turn_answers(
        &self,
        token: &CancelToken,
        sense: &str,
        conversation: &str,
    ) -> Option<Answering> {
        let job = self.turn_in(token, sense, conversation)?;
        if !self.leaves_nothing(&job.key) {
            return None;
        }
        if Self::is_owed_of_one_copy(&job) {
            let mut any_of = self.shown_owed(&job);
            any_of.retain(|key| self.leaves_nothing(key));
            return (!any_of.is_empty()).then(|| Answering {
                any_of,
                all_of: self.keys_of(&job).split_off(1),
            });
        }
        Self::comes_to_one_copy(&job).then(|| Answering {
            any_of: Vec::new(),
            all_of: self.keys_of(&job),
        })
    }

    /// The opening message of the turn that `token` belongs to, when that turn answers this chat.
    fn turn_in(&self, token: &CancelToken, sense: &str, conversation: &str) -> Option<Job> {
        lock(&self.inner.convs).running.values().find_map(|conv| {
            let turn = &conv.turn;
            let here = turn.sense_id == sense
                && turn.conversation_id == conversation
                && turn.mailbox.as_ref()?.token.shares_mailbox(token);
            here.then(|| turn.opening.clone())
        })
    }

    fn say_answered(&self, key: &str) {
        self.emit(
            "answered_by_another_copy",
            Level::Info,
            &[("key", json!(key))],
        );
    }

    /// Tells the other copies that `job` is settled, and what its turn read on the way, if one of
    /// them may be answering it too.
    pub(super) fn tell_answered(&self, job: &Job, absorbed: &[Job]) {
        if let Some(copies) = self.inner.copies.get()
            && Self::comes_to_one_copy(job)
        {
            let all = std::iter::once(job).chain(absorbed);
            let keys: Vec<String> = all.map(|job| job.key.clone()).collect();
            Arc::clone(copies).tell(&keys, job.is_cut_off());
        }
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
        let say = self.preserve_approval_decision(turn, copies.given(turn));
        if say == Say::Done {
            if !self.settle_elsewhere(&[turn.to_string()]) {
                return Say::Wait;
            }
            let store = &self.inner.store;
            if let Some(attempt) = attempt {
                if !matches!(store.expire_attempt(key, attempt, self.now()), Ok(true)) {
                    return Say::Wait;
                }
            } else {
                let _ = store.quarantine_side_effect(key, self.now());
            }
            self.say_answered(turn);
        }
        say
    }

    /// Whether another copy answered `job` while this one worked on it, asked just before the
    /// answer goes out. Only that copy's word on this very message settles it. A newer message
    /// from the agent in the chat may be the answer, sent moments ago, or something else: the
    /// answer is held until the others have said, and no longer than [`HELD_BACK`]. A wrong guess
    /// makes an answer late or double, never lost.
    pub(super) fn answered_elsewhere(&self, job: &Job) -> Say {
        let Some(copies) = self.inner.copies.get().filter(|copies| {
            (job.is_heard_by_all() || owed::is_owed_replay(&job.key)) && !copies.alone()
        }) else {
            return Say::Act;
        };
        // What came after an owed message is no answer to it, so nothing holds this one back.
        if owed::is_owed_replay(&job.key) {
            let say = if copies.answered_there(&job.key, &job.sense_id) {
                self.preserve_approval_decision(&job.key, Say::Done)
            } else {
                Say::Act
            };
            if say == Say::Done {
                // Unsaved, it is asked about again.
                if !self.settle_elsewhere(std::slice::from_ref(&job.key)) {
                    return Say::Wait;
                }
                self.say_answered(&job.key);
            }
            return say;
        }
        let p = &job.params;
        let own = self.inner.store.last_sent(&p.conversation_id, p.sent_at);
        let after = p.sent_at.max(own.ok().flatten().unwrap_or(0));
        let began = self.now();
        let chat = conv_key(&p.transport, &p.conversation_id);
        let looking = self.inner.looks.join(Looker::Chat(chat));
        loop {
            let look = looking.begin();
            if copies.done(&job.key, &job.sense_id) {
                let say = self.preserve_approval_decision(&job.key, Say::Done);
                if say == Say::Done {
                    if !self.settle_elsewhere(std::slice::from_ref(&job.key)) {
                        return Say::Wait;
                    }
                    self.say_answered(&job.key);
                }
                return say;
            }
            if self.now().saturating_sub(began) >= HELD_BACK
                || self.inner.closed.load(Ordering::SeqCst)
                || copies.nobody_on(&job.key, began)
                || !self.answered_in_chat(&job.sense_id, &p.conversation_id, after)
            {
                return Say::Act;
            }
            looking.end(look);
            std::thread::sleep(JUDGE_EVERY);
        }
    }

    /// The words the chat shows from the agent after `after_ms`, whichever machine sent them,
    /// oldest first. `None` when the sense can't tell, or takes longer than `limit`.
    pub fn said_in_chat(
        &self,
        sense_id: &str,
        conversation_id: &str,
        after_ms: u64,
        limit: Duration,
    ) -> Option<Vec<String>> {
        let asked = json!({ "conversation_id": conversation_id, "after_ms": after_ms });
        let link = self.link_for(sense_id).ok()?;
        let mut said = link.request(method::ANSWERED, &asked, limit).ok()?;
        serde_json::from_value(said["said"].take()).ok()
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
