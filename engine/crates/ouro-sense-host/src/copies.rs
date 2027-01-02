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
//!
//! A message only one machine was given goes to another copy when that machine goes quiet:
//! [`super::handover`]. One that reaches a second machine after all is left to the copy whose note
//! says that it answered (`was_answered_there`).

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
    /// Whether there are other copies, and each says that it doesn't get what comes in by `sense`,
    /// in notes read since `since_ms` and since this copy told them that it does, and of what had
    /// come by `since_ms`.
    fn no_other_hears(&self, _sense: &str, _since_ms: u64) -> bool {
        false
    }
    /// Whether another copy did the work `key`.
    fn done(&self, key: &str) -> bool;
    /// Whether another copy is known to have answered the message `key`, which its sender gave to
    /// one machine and which reached this one too. What it isn't sure of is no answer.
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
    /// Has the other copies told soon of how the chats stand here.
    fn tell(&self) {}
    /// Whether every copy that could take work over from this one can know how things stood here at
    /// `ms`, or there is none.
    fn told_since(&self, _ms: u64) -> bool {
        true
    }
    /// Whether this copy still answers the message `key`, which only one machine was given: `Done`
    /// once another copy answered it, `Wait` while one may have and this copy can't know yet, or is
    /// on it. A copy that took it over (`taken`) gives way only to an answer.
    fn still_mine(&self, _key: &str, _taken: bool) -> Say {
        Say::Act
    }
    /// Whether the copy on `machine` is up and has `sense`.
    fn is_up(&self, _machine: &str, _sense: &str) -> bool {
        false
    }
    /// Whether a word shown in a chat now is soon enough after this copy's last note, if another
    /// copy is there: what its sense then does by itself ends before that one can take over.
    fn noted_lately(&self) -> bool {
        true
    }
    /// Whether every other copy that is up has said since `since_ms` what it is on, and none is
    /// on the work `key`.
    fn nobody_on(&self, key: &str, since_ms: u64) -> bool;
}

impl Job {
    /// Whether every copy that is up gets it. What a session here brought is only here.
    fn is_heard_by_all(&self) -> bool {
        HEARD_BY_EVERY_COPY.contains(&self.sense_id.as_str()) && !self.is_news()
    }

    /// Whether its sender gave it to one machine, though it can reach another as well.
    fn is_sent_to_one(&self) -> bool {
        let a2a = self.sense_id == "a2a" && !relay::is_relay(&self.params.transport_meta);
        (a2a || self.is_handed_over())
            && self.came_from.is_none()
            && !owed::is_owed_replay(&self.key)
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
        if self.was_answered_there(&job) {
            return self.leave_to_other(&job.key);
        }
        let held = self.inner.copies.get().filter(|copies| {
            job.came_from.is_some()
                || job.is_own_again() && copies.still_mine(&job.key, false) != Say::Act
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
        job.at = self.inner.clock.instant();
        waiting.push(job);
        if waiting.len() == 1 {
            self.start_judging(copies);
        }
        self.inner.looks.held_one();
    }

    /// Whether another copy is known to have answered `job`, which reached this machine too, so it
    /// starts and joins no turn here. What the host acts on itself, a switch or the word on a card,
    /// counts on each machine.
    fn was_answered_there(&self, job: &Job) -> bool {
        let copies = self.inner.copies.get();
        job.is_sent_to_one()
            && !job.is_control()
            && !job.may_answer_card()
            && copies.is_some_and(|copies| copies.answered(&job.key))
            && self.preserve_approval_decision(&job.key, Say::Done) == Say::Done
    }

    /// How long until whoever wrote `first` in the chat `ck` has been quiet for long enough, going
    /// by what of theirs is held here and can join its turn, when only this copy can answer them.
    /// Ask before looking in the chat's own queue: a message is in that before it is held no more.
    pub(super) fn coming(&self, first: &Job, ck: &str) -> Duration {
        if !self.only_here(first) {
            return Duration::ZERO;
        }
        let settle = Duration::from_millis(self.inner.config.settle_ms);
        let now = self.inner.clock.instant();
        let session = |job: &Job| {
            let ck = conv_key(&job.params.transport, &job.params.conversation_id);
            session_of(&ck, &job.params)
        };
        let here = session_of(ck, &first.params);
        let held = lock(&self.inner.held);
        let theirs = held.iter().filter(|job| {
            !job.ask_again
                && job.sense_id == first.sense_id
                && job.params.sender_external_id == first.params.sender_external_id
                && session(job) == here
        });
        let left = |job: &Job| settle.saturating_sub(now.saturating_duration_since(job.at));
        theirs.map(left).max().unwrap_or_default()
    }

    /// Whether no other copy can answer `job`, or have answered it.
    fn only_here(&self, job: &Job) -> bool {
        let copies = self.inner.copies.get();
        let ago = (self.inner.clock.instant()).saturating_duration_since(job.at);
        let since = self.now().saturating_sub(ago.as_millis() as u64);
        job.came_from.is_none()
            && !job.ask_again
            && copies.is_some_and(|copies| copies.no_other_hears(&job.sense_id, since))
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
            for job in round {
                let chat = conv_key(&job.params.transport, &job.params.conversation_id);
                let mut say = if chats_waiting.contains(&chat) {
                    Say::Wait
                } else {
                    self.judge(copies, &job, &chat)
                };
                if say == Say::Wait {
                    chats_waiting.insert(chat);
                    continue;
                }
                if say == Say::Done && !self.confirm_reminder(&job, copies.given(&job.key)) {
                    // Its own turn records that later, without holding up the chat.
                    say = Say::Act;
                }
                if say == Say::Act {
                    let let_go = Job {
                        ask_again: false,
                        ..job.clone()
                    };
                    let same_chat = |held: &&Job| {
                        conv_key(&held.params.transport, &held.params.conversation_id) == chat
                    };
                    let in_chat = lock(&self.inner.held).iter().filter(same_chat).count();
                    // Its quiet time ran while it was held. Of several, the first would be
                    // answered before the next one joins it. Where another copy may answer too,
                    // the time from here on is when its answer shows.
                    if in_chat == 1 && self.only_here(&job) {
                        self.start_since(let_go);
                    } else {
                        self.start(let_go);
                    }
                } else {
                    self.leave_to_other(&job.key);
                }
                // A reconnect may have planned to bring it back in too.
                lock(&self.inner.returning).settled(&job.key);
                // Its chat may have put it back here already, as one held since.
                lock(&self.inner.held).retain(|held| held.key != job.key || held.at != job.at);
            }
            // Checked and left under one lock, so a message held now starts its own round.
            if lock(&self.inner.held).is_empty() || self.inner.closed.load(Ordering::SeqCst) {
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
        let say = self.judge_message(copies, job, chat);
        self.preserve_approval_decision(&job.key, say)
    }

    fn judge_message(&self, copies: &dyn Copies, job: &Job, chat: &str) -> Say {
        if self.owed_elsewhere(copies, job) {
            return Say::Done;
        }
        if job.is_own_again() {
            return copies.still_mine(&job.key, false);
        }
        if owed::is_owed_replay(&job.key) {
            match self.owed_to_me(copies, job) {
                Say::Act => {}
                Say::Wait => return Say::Wait,
                Say::Done => {
                    let settled = self.inner.store.is_peer_answered(job.message());
                    if !settled.unwrap_or(false) {
                        self.note_left_to_home(job);
                    }
                    return Say::Done;
                }
            }
        }
        let home = job.came_from.as_deref();
        if job.ask_again {
            copies.say_again(&job.key, chat, &job.sense_id, home)
        } else {
            copies.say(&job.key, chat, &job.sense_id, home)
        }
    }

    pub(super) fn preserve_approval_decision(&self, key: &str, say: Say) -> Say {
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

    /// The turn `key` is over here without an answer of its own. Should it have run before, older
    /// owed messages it was shown stay owed: the copy that answered may never have heard of them.
    pub(super) fn answers_no_other(&self, key: &str) {
        let message = ouro_arc::answers(key);
        if (message.starts_with("a2a:") || self.may_be_others(message))
            && let Err(e) = self.inner.store.mark_unanswered(key, self.now())
        {
            self.alert("turn_not_settled", key, &e.to_string());
        }
    }

    /// Another copy answered the message of the turn `key`. That settles the older ones of its chat
    /// too only where every copy hears them all.
    pub(super) fn answered_there(&self, key: &str) {
        let (store, message) = (&self.inner.store, ouro_arc::answers(key));
        let noted = match self.may_be_others(message) {
            true => store.note_peer_answered(message, self.now()),
            false => store.settle_owed(key, self.now()),
        };
        if let Err(e) = noted {
            self.alert("turn_not_settled", key, &e.to_string());
        }
        self.answers_no_other(key);
    }

    fn leave_to_other(&self, key: &str) {
        self.answers_no_other(key);
        let _ = self.inner.store.complete_turn(key);
        self.heard_elsewhere(key);
        self.emit(
            "answered_by_another_copy",
            Level::Info,
            &[("key", json!(key))],
        );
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
                let done = copies.done(&m.inbound_key)
                    && self.preserve_approval_decision(&m.inbound_key, Say::Done) == Say::Done;
                if done {
                    self.answered_there(&m.inbound_key);
                    self.heard_elsewhere(&m.inbound_key);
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
            let say = self.may_take(copies.as_ref(), &job, &ck);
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
            (ck, first) = self.hand_back(copies, ck, first, &job.key, say)?;
        }
    }

    fn may_take(&self, copies: &dyn Copies, job: &Job, chat: &str) -> Say {
        if self.owed_elsewhere(copies, job) || copies.done(&job.key) {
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
        let handed_over = self.says_of_handed_over(key);
        let (Some(turn), Some(copies)) = (turn, self.inner.copies.get()) else {
            // A notice, such as words on the way to an answer.
            if handed_over == Say::Done {
                let store = &self.inner.store;
                let _ = match attempt {
                    Some(attempt) => store.expire_attempt(key, attempt, self.now()).map(drop),
                    None => store.quarantine_side_effect(key, self.now()).map(drop),
                };
            }
            return handed_over;
        };
        let say = match handed_over {
            Say::Act => self.preserve_approval_decision(turn, copies.given(turn)),
            say => say,
        };
        if say == Say::Done {
            let store = &self.inner.store;
            if let Some(attempt) = attempt {
                if !matches!(store.expire_attempt(key, attempt, self.now()), Ok(true)) {
                    return Say::Wait;
                }
            } else {
                let _ = store.quarantine_side_effect(key, self.now());
            }
            self.answered_there(turn);
            self.heard_elsewhere(turn);
            self.emit(
                "answered_by_another_copy",
                Level::Info,
                &[("key", json!(turn))],
            );
        }
        say
    }

    /// Whether another copy answered `job` while this one worked on it, asked just before the
    /// answer goes out. Only that copy's word on this very message settles it. A newer message
    /// from the agent in the chat may be the answer, sent moments ago, or something else: the
    /// answer is held until the others have said, and no longer than [`HELD_BACK`]. A wrong guess
    /// makes an answer late or double, never lost.
    pub(super) fn answered_elsewhere(&self, job: &Job) -> Say {
        if job.is_handed_over() {
            if self.inner.copies.get().is_none() {
                return Say::Act;
            }
            // One that decided an approval is this copy's alone to finish.
            let say = self.preserve_approval_decision(&job.key, Say::Done);
            if say != Say::Done {
                return say;
            }
            return match self.taken_over(job) {
                true => Say::Done,
                false => Say::Act,
            };
        }
        if job.is_sent_to_one() {
            if !self.was_answered_there(job) {
                return Say::Act;
            }
            // What else its turn read, that copy may never have got.
            lock(&self.inner.given_way).insert(job.key.clone());
            self.heard_elsewhere(&job.key);
            self.answers_no_other(&job.key);
            self.emit(
                "answered_by_another_copy",
                Level::Info,
                &[("key", json!(job.key))],
            );
            return Say::Done;
        }
        let Some(copies) = self.inner.copies.get().filter(|copies| {
            (job.is_heard_by_all() || owed::is_owed_replay(&job.key)) && !copies.alone()
        }) else {
            return Say::Act;
        };
        // What came after an owed message is no answer to it, so nothing holds this one back.
        if owed::is_owed_replay(&job.key) {
            let say = if copies.done(&job.key) {
                self.preserve_approval_decision(&job.key, Say::Done)
            } else {
                Say::Act
            };
            if say == Say::Done {
                let message = ouro_arc::answers(&job.key);
                let _ = self.inner.store.settle_owed(message, self.now());
                self.heard_elsewhere(message);
                self.emit(
                    "answered_by_another_copy",
                    Level::Info,
                    &[("key", json!(job.key))],
                );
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
            if copies.done(&job.key) {
                let say = self.preserve_approval_decision(&job.key, Say::Done);
                if say == Say::Done {
                    self.heard_elsewhere(&job.key);
                    self.emit(
                        "answered_by_another_copy",
                        Level::Info,
                        &[("key", json!(job.key))],
                    );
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
