//! A person who writes while their chat's turn is busy or stuck hears something true within a
//! minute.
//!
//! While a turn runs, the host keeps the messages nothing has answered yet ([`Unheard`]). When
//! nothing has reached the chat [`ANSWER_AFTER_MS`] after the last of them, one ordinary turn
//! runs beside the busy one, in the session `<chat>#side`. It is told what they wrote, what the
//! busy turn was asked and how long that has run, and its words go straight out, into the chat's
//! history and to the busy turn. There is one per chat, only where people type.
//!
//! Work is never started twice: whoever read a message first does what it asks. What the busy
//! turn has read stays its own, and the side turn can only look things up and say how it stands.
//! What it hasn't read is marked as taken before the side turn starts, and the side turn may do
//! something small.
//!
//! A message that is only a word for wait pauses the busy turn at once, and a side turn answers it.
//! Any other one is put to the model first ([`Host::ask_whether_to_wait`]), while the turn runs on.
//!
//! What a side turn took comes in again once it ends, as a message of its own ([`BACK`]), with what
//! that turn wrote and did: it may have failed, or only promised. The running turn reads it, or it
//! starts one, and that turn does what is left. It is journaled before the side turn starts, so a
//! restart brings it in too.
//!
//! The busy turn may stay stuck, so whoever a side turn answered hears how it stands again until
//! that turn is over ([`Followed`]), first after [`NEWS_AFTER_MS`], then after twice as long each
//! time. One that failed with nothing sent is tried again after [`ANSWER_AFTER_MS`], and that
//! doubles too. A side turn that only follows up stops when someone writes, who comes first, and
//! when the busy turn is over. One that answers whoever paused the turn stops when they write
//! again: what it was about to say or do with the paused work may no longer be what they want.

use super::*;
use crate::control::WaitWord;
use crate::runner::{Beside, DECIDE_WITHIN, Hold, Running, RunningJob, SILENT_REPLY, Wait};
use ouro_arc::SIDE_TURN_PREFIX as SIDE;
use ouro_core::waiting::BESIDE;

/// How long nothing may reach the chat after a message.
// 30 s: this lane 12-27, ouroboros#3756's minute less the 16 s a slow reply took there, A_MOMENT_MS and 2 s to start; measured
const ANSWER_AFTER_MS: u64 = 30_000;

/// How long after the first of several messages their sender may still be on one thought.
// 2 min: Slugger 12-26, ouroboros#3756, the longest anyone who keeps writing waits; guess, not measured
const ONE_THOUGHT_MS: u64 = 120_000;

/// How much longer a turn gets that is writing its answer, or has only now got going.
// 10 s: Slugger 12-26, ouroboros#3756, about what a last sentence takes; guess, not measured
const A_MOMENT_MS: u64 = 10_000;

/// How long nothing may reach the chat after a side turn that said how a message stands, or chose
/// not to, before another does. It doubles each time, so a turn stuck for a day brings seven.
// 10 min: this lane 12-27, ouroboros#3826, about when "I'll do that next" starts to sound forgotten; guess, not measured
const NEWS_AFTER_MS: u64 = 600_000;

/// How often a running turn's chat is looked at.
// 1 s: this lane 12-26, small beside the 30 s it times, and nothing is read until someone waits; guess, not measured
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Added to a message the busy turn hasn't read when a side turn takes it.
const TAKEN: &str = "[Your side turn is on this one, because you were busy. What it says to them \
     shows up here, so leave it be for now: when that turn ends, this comes to you again with what \
     it said and did, for you to do what is left.]";

/// How the note on a message a side turn hands back starts and ends.
pub const HANDED_BACK: [&str; 2] = [
    "[Your side turn took this one while you were busy.",
    "with nothing else to say, reply NO_REPLY.]",
];

/// How what a side turn is asked starts.
pub const BRIEF: &str = "[You are answering beside yourself.";

/// Starts the journal key of a message a side turn took, followed by the message's own.
const BACK: &str = "back:";

/// The journal key a message comes in again under once the side turn that took it ends.
pub(super) fn back_key(key: &str) -> String {
    format!("{BACK}{key}")
}

/// The key a side turn that starts from message `key` sends under. One that follows up, `again_at`
/// a time, sends a message of its own.
fn side_key(key: &str, again_at: Option<u64>) -> String {
    match again_at {
        Some(at) => format!("{SIDE}{key}@{at}"),
        None => format!("{SIDE}{key}"),
    }
}

/// The key of the message that the side turn sending as `key` starts from.
pub(super) fn answered_beside(key: &str) -> Option<&str> {
    let first = key.strip_prefix(SIDE)?;
    let digits = |at: &str| !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit());
    let again = first.rsplit_once('@').filter(|(_, at)| digits(at));
    Some(again.map_or(first, |(first, _)| first))
}

/// The session a chat's side turns run in.
pub(super) fn session(ck: &str) -> String {
    format!("{ck}{BESIDE}")
}

/// The note on a message a side turn hands back: what it `wrote` and what it `did`. Only the note
/// itself ends in [`HANDED_BACK`]'s words, so whoever cuts it out finds all of it.
fn back_note(wrote: &str, did: &str) -> String {
    let [start, end] = HANDED_BACK;
    let told = format!("{wrote} {did}")
        .replace(start, "…")
        .replace(end, "…");
    format!(
        "{start} That turn is over, so what is left of it is yours now.{told} They may have \
         written since. If anything newer changes or cancels this, go by that. Otherwise do what \
         they ask that isn't done, such as something they were told comes next. If they have \
         their answer and nothing is left to do, don't write to them about it again: {end}"
    )
}

/// A message a side turn was on, which the chat's turn has. Its sender hears how it stands until
/// that turn is over.
struct Followed {
    job: Job,
    /// When something last reached the chat, or a side turn last ended.
    since_ms: u64,
    /// How long after that a side turn says how it stands. It doubles each time one tried, so one
    /// that keeps failing tries ever less often.
    wait_ms: u64,
    /// The side turns that were on it, by key, oldest first.
    sides: Vec<String>,
    /// Whether the last of them stopped for something newer from its sender, whose answer is to
    /// cover this too.
    gave_way: bool,
}

impl Followed {
    fn due(&self) -> u64 {
        self.since_ms + self.wait_ms
    }
}

/// What a chat's turn owes a word.
#[derive(Default)]
pub(super) struct Unheard {
    /// The messages nothing has reached the chat since, with when each came, oldest first.
    waiting: Vec<(u64, Job)>,
    /// The messages a side turn was on.
    followed: Vec<Followed>,
    /// The first message of the side turn that is following up now, and what stops it.
    following: Option<(String, CancelToken)>,
    /// What stops the side turn that is answering whoever paused the turn.
    answering_pause: Option<CancelToken>,
    /// Whether the turn is writing something nobody sees yet.
    writing: bool,
    /// When the turn last started, or last waited for a model that is out.
    held_ms: u64,
}

impl Unheard {
    /// `job` came at `now`, and its sender is owed a word. A side turn may have `told` them one.
    pub(super) fn owe(&mut self, job: Job, told: bool, now: u64) {
        if job.key.starts_with(BACK) {
            self.follow(job, if told { NEWS_AFTER_MS } else { ANSWER_AFTER_MS }, now);
            return;
        }
        self.waiting.push((now, job));
        if let Some((_, stop)) = &self.following {
            stop.cancel();
        }
    }

    fn follow(&mut self, job: Job, wait_ms: u64, since_ms: u64) {
        self.followed.push(Followed {
            since_ms,
            wait_ms,
            sides: job.side_turn.iter().cloned().collect(),
            gave_way: false,
            job,
        });
    }

    /// Keeps the messages that are `still` waiting for a turn.
    pub(super) fn retain(&mut self, still: impl Fn(&Job) -> bool) {
        self.waiting.retain(|(_, job)| still(job));
        self.followed.retain(|followed| still(&followed.job));
        let over = |key: &str| !self.followed.iter().any(|f| f.job.key == key);
        if let Some((_, stop)) = self.following.as_ref().filter(|(key, _)| over(key)) {
            stop.cancel();
        }
    }

    /// Something reached the chat at `at`, which answers those waiting unless they are `kept`.
    fn heard(&mut self, at: u64, kept: impl Fn(&Job) -> bool) {
        self.waiting.retain(|(came, job)| *came > at || kept(job));
        // What they heard may not have been about it, so its sender still hears how it stands.
        for followed in &mut self.followed {
            followed.since_ms = followed.since_ms.max(at + 1);
        }
    }

    fn due(&self) -> Option<u64> {
        let said_all = self.waiting.first().zip(self.waiting.last());
        let said_all = said_all
            .map(|((first, _), (last, _))| (last + ANSWER_AFTER_MS).min(first + ONE_THOUGHT_MS));
        let news = self.followed.iter().map(Followed::due).min();
        let more = if self.writing { A_MOMENT_MS } else { 0 };
        // Whoever wrote just now comes first, once they have said it all.
        let due = said_all.or(news)? + more;
        Some(due.max(self.held_ms + A_MOMENT_MS))
    }

    /// The message a side turn would answer first, and since when nothing has reached the chat.
    fn first(&self) -> Option<(u64, &Job)> {
        let waiting = self.waiting.first().map(|(came, job)| (*came, job));
        waiting.or_else(|| {
            let next = self.followed.iter().min_by_key(|followed| followed.due())?;
            Some((next.since_ms, &next.job))
        })
    }
}

/// What a side turn is started with.
struct Errand {
    key: String,
    /// Whether a side turn was on them before, so it only says how they stand.
    again: bool,
    /// The messages it answers, all from one person.
    jobs: Vec<Job>,
    /// The side turns that were on them before, by key, oldest first.
    sides: Vec<String>,
    /// What stops it.
    stop: CancelToken,
    /// When the first came.
    since_ms: u64,
    /// How many of them, from the first, the busy turn hadn't read, so they are marked as taken.
    taken: usize,
    /// The busy turn's session, and what it runs on.
    chat: String,
    /// How long it has run, and how long since anything in it moved.
    ran_ms: u64,
    still_ms: u64,
    /// The message it opened with, when that isn't one of `jobs`.
    asked: Option<String>,
    /// Its control handle, when they told it to wait and it does, and whether the model only
    /// took them to mean that.
    paused: Option<CancelToken>,
    guessed: bool,
    /// Whether someone else told it to wait and it does.
    held_by_other: bool,
    /// What else they wrote that this answer is to cover, oldest first: all that waits for a
    /// paused turn, and what the side turn before gave way on.
    earlier: Vec<Job>,
}

impl Errand {
    /// Whether the busy turn has read none of them, so what they ask is the side turn's to do.
    fn takes(&self) -> bool {
        self.taken == self.jobs.len()
    }

    /// The key of the chat it is in.
    fn chat_key(&self) -> String {
        let p = &self.jobs[0].params;
        conv_key(&p.transport, &p.conversation_id)
    }
}

impl Job {
    /// Whether the same person wrote `other`, where the same session answers.
    fn same_writer(&self, other: &Self, ck: &str) -> bool {
        self.sense_id == other.sense_id
            && self.params.sender_external_id == other.params.sender_external_id
            && session_of(ck, &self.params) == session_of(ck, &other.params)
    }

    /// Marks it as taken by a side turn, for whichever turn reads it. Returns the words it steered
    /// with, and those it does now. `None` when it steered with none, or was taken before.
    fn take(&mut self) -> Option<(String, String)> {
        if self.taken() {
            return None;
        }
        let waited = self.waited.take();
        self.waited = Some(waited.map_or(TAKEN.into(), |line| format!("{TAKEN}\n{line}")));
        let was = self.steer.clone()?;
        let now = format!("{TAKEN}\n{was}");
        self.steer = Some(now.clone());
        Some((was, now))
    }

    fn taken(&self) -> bool {
        self.waited.as_deref().is_some_and(|w| w.starts_with(TAKEN))
    }
}

/// How often to look whether something runs for a turn that hasn't read a message yet.
// 500 ms: this lane 12-29, ouroboros#4105, soon beside the seconds a model's step takes; guess, not measured
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// What a turn is told when what they wrote may mean that the chat's jobs should wait.
const JOBS_HELD: &str = "[What they wrote may mean they want jobs you handed off here to wait, so some or all of them are on hold: those that `paused_work` lists now, and no others. Tell them what is on hold, and let it carry on only if they clearly still want it.]";

/// What was asked about the jobs of a chat, for a message.
struct JobsAsked {
    /// The jobs that ran then, each with the last words it had been told. A later one may be what
    /// the message asked for, and so may words told since. One the agent let go on after it was
    /// held is not among them any more either.
    known: Vec<(String, u32)>,
    came: Came,
}

impl JobsAsked {
    /// Those of `jobs` it asked about, as they were then.
    fn among(&self, mut jobs: Vec<RunningJob>) -> Vec<RunningJob> {
        jobs.retain(|job| self.known.contains(&(job.id.clone(), job.words)));
        jobs
    }
}

fn as_known(jobs: &[RunningJob]) -> Vec<(String, u32)> {
    jobs.iter().map(|job| (job.id.clone(), job.words)).collect()
}

/// Where a message is that isn't waiting to be read by a turn that runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In the queue, for a turn of its own.
    Waits,
    /// The turn that runs was opened by it, or has read it.
    Read,
}

impl Mailbox {
    /// The messages the turn hasn't read yet, and its control handle.
    fn unread(&mut self) -> (impl Iterator<Item = &mut Job>, &CancelToken) {
        let read = (self.steers.len()).saturating_sub(self.token.steering_len());
        (self.steers.iter_mut().skip(read).flatten(), &self.token)
    }
}

impl Turn {
    /// Pauses the turn, or lets it go on.
    pub(super) fn hear(&mut self, word: WaitWord) {
        (self.guessed, self.partly) = (false, false);
        let Some(token) = self.open_mailbox().map(|mailbox| &mailbox.token) else {
            return;
        };
        match word {
            WaitWord::Wait => token.pause(),
            WaitWord::GoOn => {
                token.carry_on();
            }
        }
    }

    /// Its control handle while it is paused, for a message from whoever it answers.
    fn paused_for(&self, job: &Job, ck: &str) -> Option<CancelToken> {
        let token = &self.mailbox.as_ref()?.token;
        (token.is_paused() && self.same_voice(job, ck)).then(|| token.clone())
    }
}

/// The turn a message came during, and how often that had been told to go on by then.
#[derive(Clone)]
pub(super) struct CameDuring {
    token: CancelToken,
    went_on: u64,
}

/// The turn a message came during, if one ran, and how often its sender had said to go on by then.
#[derive(Clone)]
pub(super) struct Came {
    during: Option<CameDuring>,
    let_go: u64,
}

/// A question to the model whether a message means that what runs for its sender should wait.
struct Question {
    token: CancelToken,
    went_on: u64,
    /// Whether it paused the turn.
    paused: bool,
    /// Its place among the turn's questions.
    nth: u64,
}

impl Conv {
    /// `job` came at `now`, and its sender is owed a word. A side turn may have `told` them one.
    pub(super) fn owe(&mut self, job: Job, told: bool, now: u64, ck: &str) {
        let newer = !job.key.starts_with(BACK) && self.turn.same_voice(&job, ck);
        // Before the turn hears it, so that what the side turn was about to do can't undo it.
        if let Some(stop) = self.unheard.answering_pause.as_ref().filter(|_| newer) {
            stop.cancel();
        }
        self.unheard.owe(job, told, now);
    }

    /// Something reached the chat at `at`. It answers nobody whose turn is paused: they still have
    /// to hear that.
    fn heard(&mut self, at: u64, ck: &str) {
        let turn = &self.turn;
        (self.unheard).heard(at, |job| turn.paused_for(job, ck).is_some());
    }

    /// Whether the message `key` still waits to be read, and no side turn has it unless `taken`.
    fn unread(&mut self, key: &str, taken: bool) -> bool {
        let waits = |job: &Job| job.key == key && (taken || !job.taken());
        self.queue.iter().any(waits)
            || (self.turn.open_mailbox())
                .is_some_and(|mailbox| mailbox.unread().0.any(|job| waits(job)))
    }

    /// Where `job` is. `None` when a turn that runs still has to read it, when a side turn answers
    /// for that one, and when it has been dealt with.
    fn place(&mut self, job: &Job, ck: &str) -> Option<Place> {
        if self.queue.iter().any(|waits| waits.key == job.key) {
            return Some(Place::Waits);
        }
        let turn = &self.turn;
        if turn.ended || !turn.same_voice(job, ck) {
            return None;
        }
        let steers = turn
            .mailbox
            .iter()
            .flat_map(|mailbox| mailbox.steers.iter().flatten());
        let has = turn.key == job.key
            || turn
                .absorbed
                .iter()
                .chain(steers)
                .any(|read| read.key == job.key);
        let paused = turn
            .mailbox
            .as_ref()
            .is_some_and(|mailbox| mailbox.token.is_paused());
        (has && !paused && !self.unread(&job.key, true)).then_some(Place::Read)
    }

    /// Whether the turn that runs, and isn't paused, still has to read `job`.
    fn is_yet_to_read(&mut self, job: &Job, ck: &str, came: &Came) -> bool {
        let paused = |mailbox: &Mailbox| mailbox.token.is_paused();
        !self.went_on_since(came, job, ck)
            && self
                .turn
                .mailbox
                .as_ref()
                .is_some_and(|mailbox| !paused(mailbox))
            && self.queue.iter().all(|waits| waits.key != job.key)
            && self.unread(&job.key, true)
    }

    /// How often the sender of `job` has said to go on.
    fn let_go(&self, job: &Job, ck: &str) -> u64 {
        let said = self.let_go.get(&session_of(ck, &job.params));
        said.copied().unwrap_or_default()
    }

    /// Whether they said to go on since `job` `came`, or a side turn let the turn go on for them.
    fn went_on_since(&self, came: &Came, job: &Job, ck: &str) -> bool {
        let turn = self.turn.mailbox.as_ref().zip(came.during.as_ref());
        self.let_go(job, ck) != came.let_go
            || turn.is_some_and(|(mailbox, came)| {
                came.token.shares_mailbox(&mailbox.token) && came.went_on != mailbox.token.went_on()
            })
    }

    /// The turn that `job`, coming now, comes during.
    pub(super) fn came_during(&self, job: &Job, ck: &str) -> Came {
        let token = self
            .turn
            .mailbox
            .as_ref()
            .map(|mailbox| mailbox.token.clone());
        let during = token.map(|token| CameDuring {
            went_on: token.went_on(),
            token,
        });
        Came {
            during,
            let_go: self.let_go(job, ck),
        }
    }

    /// What to ask the model about `job` and the jobs of its chat alone, with what its sender wrote
    /// before and after that nothing has begun to answer.
    fn jobs_question(
        &mut self,
        job: &Job,
        ck: &str,
        came: &Came,
        jobs: Vec<RunningJob>,
    ) -> Option<Running> {
        let place = self.place(job, ck)?;
        if self.went_on_since(came, job, ck) {
            return None;
        }
        let turn = &self.turn;
        let text = |job: &Job| job.said().map(|said| said.text);
        let opened = turn.same_voice(job, ck) && !turn.ended;
        let begun = turn.mailbox.is_some();
        let mut said = Vec::new();
        let mut asked = None;
        if opened && !begun {
            said.push(&turn.opening);
            said.extend(&turn.absorbed);
        } else if opened && turn.key != job.key {
            asked = text(&turn.opening);
        }
        said.extend(&self.queue);
        said.retain(|other| other.same_writer(job, ck));
        if place == Place::Read && begun || said.iter().all(|other| other.key != job.key) {
            said = vec![job];
        }
        let running = Running {
            asked,
            said: said.into_iter().filter_map(text).collect(),
            jobs,
            ..Running::default()
        };
        (!running.said.is_empty()).then_some(running)
    }

    /// Tells the turn that runs that `jobs` are on hold, before it says or starts anything, or as it
    /// begins.
    pub(super) fn tell_of_held_jobs(&mut self, jobs: HeldJobs) {
        let Some(mailbox) = self.turn.mailbox.as_mut() else {
            self.turn.held_early.push(jobs);
            return;
        };
        mailbox.token.steer_first(JOBS_HELD);
        self.turn.held_notes.push((mailbox.steers.len(), jobs));
        mailbox.steers.push(None);
    }

    /// What to ask the model about `job`, which `came` then, with these `jobs` running for the
    /// chat. `None` when they said to go on since, when nothing that runs is its sender's to stop,
    /// or their turn has read it. While that is paused, only what still runs beside it counts.
    fn question(
        &mut self,
        job: &Job,
        ck: &str,
        came: &Came,
        jobs: Vec<RunningJob>,
    ) -> Option<(Question, Running)> {
        let token = self.turn.open_mailbox()?.token.clone();
        let paused = token.is_paused();
        if !self.turn.same_voice(job, ck) || !self.unread(&job.key, paused) {
            return None;
        }
        let calls = token.under_way();
        let runs = match paused {
            true => self.turn.partly && !jobs.is_empty(),
            false => !(calls.is_empty() && jobs.is_empty()),
        };
        if !runs {
            return None;
        }
        let went_on = token.went_on();
        if self.went_on_since(came, job, ck) {
            return None;
        }
        self.turn.questions += 1;
        let waiting = self.unheard.waiting.iter().map(|(_, job)| job);
        // Something may have reached the chat since it came, or a side turn may have it.
        let gone = waiting.clone().all(|waits| waits.key != job.key);
        let theirs = waiting.chain(gone.then_some(job));
        let theirs =
            theirs.filter(|job| job.key != self.turn.opening.key && self.turn.same_voice(job, ck));
        let running = Running {
            asked: self.turn.opening.said().map(|said| said.text),
            said: theirs.filter_map(Job::said).map(|said| said.text).collect(),
            calls,
            jobs,
        };
        if running.said.is_empty() {
            return None;
        }
        let question = Question {
            went_on,
            token,
            paused: false,
            nth: self.turn.questions,
        };
        Some((question, running))
    }

    /// Acts at `now` on the `answer` to what was `asked` about `job`, with these `jobs` running for
    /// the chat. Whether the turn is paused for it: not once it has read the message, was told to
    /// go on since, or a later question was answered with no. An answer that comes after a
    /// question paused only part of the work still counts, though a side turn has the message.
    fn answered(
        &mut self,
        asked: &mut Question,
        job: &Job,
        answer: Wait,
        jobs: Vec<RunningJob>,
        now: u64,
    ) -> bool {
        let same = |mailbox: &Mailbox| mailbox.token.shares_mailbox(&asked.token);
        if !self.turn.mailbox.as_ref().is_some_and(same) {
            return false;
        }
        if answer == Wait::No {
            self.turn.ruled_out = self.turn.ruled_out.max(asked.nth);
            return false;
        }
        let running = Running {
            calls: asked.token.under_way(),
            jobs,
            ..Running::default()
        };
        let paused = asked.token.is_paused();
        let unread = self.unread(&job.key, false);
        let widens = paused && self.turn.partly && self.unread(&job.key, true);
        let outdated = asked.token.went_on() != asked.went_on
            || self.turn.ruled_out > asked.nth
            || !(asked.paused || unread || widens);
        if outdated || !answer.pauses(&running) {
            return false;
        }
        self.turn.guessed |= !paused;
        self.turn.partly = answer == Wait::Unsure && (!paused || self.turn.partly);
        asked.token.pause();
        // Words that reached the chat since the message came answered it, but not the pause.
        let mut waiting = self.unheard.waiting.iter();
        if !asked.paused && unread && waiting.all(|(_, waits)| waits.key != job.key) {
            self.unheard.owe(job.clone(), false, now);
        }
        asked.paused = true;
        true
    }

    /// Puts first the oldest message from whoever told the turn to wait. False when none waits.
    fn paused_first(&mut self, ck: &str) -> bool {
        let waiting = &mut self.unheard.waiting;
        let theirs = |(_, job): &(u64, Job)| self.turn.paused_for(job, ck).is_some();
        let Some(at) = waiting.iter().position(theirs) else {
            return false;
        };
        waiting[..=at].rotate_right(1);
        true
    }

    /// Takes the message `key` for a side turn, unless the busy turn has read it.
    fn take(&mut self, key: &str) -> bool {
        if let Some(job) = self.queue.iter_mut().find(|job| job.key == key) {
            job.take();
            return true;
        }
        let Some(mailbox) = self.turn.open_mailbox() else {
            return false;
        };
        let (mut unread, token) = mailbox.unread();
        let words = unread.find(|job| job.key == key).and_then(Job::take);
        words.is_some_and(|(was, now)| {
            let noted = |words: &str| format!("{JOINED_APART}\n{words}");
            token.reword(&was, &now) || token.reword(&noted(&was), &noted(&now))
        })
    }

    /// The errand the oldest unanswered message starts, with every other its sender left.
    fn errand(&mut self, ck: &str, now_ms: u64) -> Option<Errand> {
        let (since_ms, first) = self.unheard.first()?;
        let (first, again) = (first.clone(), self.unheard.waiting.is_empty());
        let same = |job: &Job| job.same_writer(&first, ck);
        let (jobs, others) = std::mem::take(&mut self.unheard.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, job)| same(job));
        self.unheard.waiting = others;
        let paused = self.turn.paused_for(&first, ck);
        let earlier = (self.unheard.followed.iter())
            .filter(|followed| (paused.is_some() || followed.gave_way) && !again)
            .filter(|followed| same(&followed.job));
        let (mut sides, mut had) = (Vec::<String>::new(), Vec::new());
        let mut had_by = |keys: &[String]| {
            for side in keys {
                if !sides.contains(side) {
                    sides.push(side.clone());
                }
            }
        };
        for followed in earlier {
            had.push(followed.job.clone());
            had_by(&followed.sides);
        }
        let mut jobs: Vec<Job> = jobs.into_iter().map(|(_, job)| job).collect();
        let taken = jobs.iter().take_while(|job| self.take(&job.key)).count();
        // What it takes is followed once it comes back.
        for job in &jobs[taken..] {
            (self.unheard).follow(job.clone(), ANSWER_AFTER_MS, now_ms);
        }
        let key = side_key(&first.key, again.then_some(now_ms));
        let stop = CancelToken::new();
        self.unheard.answering_pause = paused.is_some().then(|| stop.clone());
        if again {
            self.unheard.following = Some((first.key.clone(), stop.clone()));
            // One word covers all of theirs, and each such word is a message of its own.
            for followed in &mut self.unheard.followed {
                if same(&followed.job) {
                    followed.wait_ms *= 2;
                    jobs.push(followed.job.clone());
                    had_by(&followed.sides);
                }
            }
        }
        let busy = self.snapshot(now_ms);
        let opening = &self.turn.opening;
        let asked = (jobs.iter().all(|job| job.key != opening.key))
            .then(|| opening.said())
            .flatten();
        Some(Errand {
            key,
            again,
            jobs,
            sides,
            stop,
            since_ms,
            taken,
            chat: busy.session_id,
            ran_ms: now_ms.saturating_sub(busy.started_ms),
            still_ms: busy.still_ms,
            asked: asked.map(|said| said.text),
            guessed: self.turn.guessed,
            held_by_other: paused.is_none()
                && (self.turn.mailbox.as_ref()).is_some_and(|mailbox| mailbox.token.is_paused()),
            paused,
            earlier: had,
        })
    }

    /// The person has had `sent`: a handed line with the same words that the turn hasn't read no
    /// longer says that they haven't.
    pub(super) fn already_went(&mut self, sent: &OutboundParams) {
        let framed = |job: &mut Job| {
            let handed = Handed::of(&job.params).filter(|handed| {
                handed.key != sent.idempotency_key
                    && handed.in_reply_to == sent.in_reply_to.as_deref()
                    && handed.text.trim() == sent.text.trim()
            })?;
            let (was, now) = (job.steer.clone()?, handed.went());
            job.steer = Some(now.clone());
            Some((was, now))
        };
        self.queue.iter_mut().for_each(|job| {
            framed(job);
        });
        if let Some(mailbox) = self.turn.open_mailbox() {
            let (unread, token) = mailbox.unread();
            for (was, now) in unread.filter_map(framed) {
                token.reword(&was, &now);
            }
        }
    }
}

impl Host {
    pub(super) fn on_conv<T>(&self, ck: &str, f: impl FnOnce(&mut Conv) -> T) -> Option<T> {
        lock(&self.inner.convs).get_mut(ck).map(f)
    }

    /// Whether `job` is a person's message that the agent owes a word: not a control phrase, a
    /// reaction, an answer to a card, what another session handed over or group talk, and in a chat that a message sent unprompted
    /// reaches.
    pub(super) fn owes_a_word(&self, job: &Job, ck: &str) -> bool {
        let p = &job.params;
        let typed = (lock(&self.inner.links).get(&job.sense_id))
            .is_some_and(|link| link.capabilities.typing);
        let answers_card = matches!(job.bound_approval, IngressApprovalContext::Open(_));
        typed
            && (job.said().is_some() || !job.files.is_empty())
            && !(answers_card || job.is_handed() || owed::is_owed_replay(&job.key))
            && !(job.is_late_file() || job.is_control() || job.is_bare_reaction())
            && self.reply_to(job, &session_of(ck, p)).is_some()
            && (!identity::is_group(&p.transport, &p.transport_meta) || self.is_for_me(p))
    }

    /// The [`WaitWord`] that `job`, a message the agent owes a word, is, when it is nothing more.
    pub(super) fn wait_word(&self, job: &Job) -> Option<WaitWord> {
        let said = job.said().filter(|_| job.files.is_empty())?;
        control::wait_word(&said.text, &self.inner.config.agent_id)
    }

    /// Tells the sub-agents and jobs of the chat of `p` the `word` its turn has `heard`, after the
    /// turn, so none it was starting is missed. A group's don't stop, since nothing says which of
    /// its people one is for, but the one its turn was starting did, so it goes on with the turn.
    pub(super) fn tell_jobs(&self, word: WaitWord, heard: bool, p: &InboundParams, ck: &str) {
        let (session, runner) = (session_of(ck, p), &self.inner.runner);
        let group = identity::is_group(&p.transport, &p.transport_meta);
        match word {
            WaitWord::Wait if !group => {
                runner.pause_jobs(&session, Hold::All, None);
            }
            WaitWord::GoOn if !group || heard => runner.carry_on_jobs(&session),
            _ => {}
        }
    }

    /// Pauses what runs for the sender of `job`, which `came` then and their busy turn hasn't read,
    /// when the model takes it to mean that. When the model can't tell, or takes too long, only what can't
    /// be undone pauses.
    pub(super) fn ask_whether_to_wait(&self, job: Job, came: Came, ck: String) {
        let host = self.clone();
        std::thread::spawn(move || {
            let (mut about_jobs, mut question, running) = loop {
                // Outside the lock: a runner may read its store for them.
                let jobs = host.jobs_of(&job, &ck);
                let about_jobs = JobsAsked {
                    known: as_known(&jobs),
                    came: came.clone(),
                };
                let asked = host.on_conv(&ck, |conv| {
                    let asked = conv.question(&job, &ck, &came, jobs);
                    asked.ok_or_else(|| conv.is_yet_to_read(&job, &ck, &came))
                });
                match asked {
                    Some(Ok((question, running))) => break (about_jobs, question, running),
                    // Nothing runs yet, but the step it is in may hand off the wrong job.
                    Some(Err(true)) => std::thread::sleep(LOOK_AGAIN),
                    // Its turn has read it already, or a turn that isn't its sender's holds it up.
                    // The jobs may run on for minutes before anything acts on it.
                    Some(Err(false)) => return host.ask_whether_jobs_wait(job, came, ck),
                    None => return,
                }
            };
            host.ask_the_model(running, |answer| {
                let (jobs, now) = (host.jobs_of(&job, &ck), host.now());
                let paused = host.on_conv(&ck, |conv| {
                    conv.answered(&mut question, &job, answer, jobs, now)
                });
                if paused == Some(true) && !host.in_group(&job) {
                    let which = match answer {
                        Wait::Unsure => Hold::CannotUndo,
                        _ => Hold::All,
                    };
                    let session = session_of(&ck, &job.params);
                    let (jobs, answered) = host.jobs_but_answers(&job, &ck);
                    let those =
                        answered.then(|| jobs.into_iter().map(|job| job.id).collect::<Vec<_>>());
                    (host.inner.runner).pause_jobs(&session, which, those.as_deref());
                    // A "carry on" that came between the two pauses had nothing to let go yet.
                    let token = &question.token;
                    if token.went_on() != question.went_on && !token.is_paused() {
                        host.inner.runner.carry_on_jobs(&session);
                    }
                } else if host.on_conv(&ck, |conv| conv.turn.ruled_out <= question.nth)
                    == Some(true)
                {
                    // The turn read it first and goes on, or ended before it did.
                    host.hold_jobs(&mut about_jobs, &job, &ck, answer);
                }
            });
        });
    }

    /// Gives `decide` what the model says of `running`: that it can't tell when it takes too long,
    /// and then its answer too.
    fn ask_the_model(&self, running: Running, mut decide: impl FnMut(Wait)) {
        let (tell, told) = std::sync::mpsc::channel();
        let runner = self.inner.runner.clone();
        std::thread::spawn(move || {
            let _ = tell.send(runner.should_wait(&running));
        });
        match told.recv_timeout(DECIDE_WITHIN) {
            Ok(answer) => decide(answer),
            Err(why) => {
                decide(Wait::Unsure);
                if why == RecvTimeoutError::Timeout
                    && let Ok(answer) = told.recv()
                {
                    decide(answer);
                }
            }
        }
    }

    /// Asks the same of `job` for the chat's background jobs alone, when no turn of its sender's has
    /// yet to read it: it opened one, was read at once, or waits for one of its own. A turn may take
    /// minutes to act on it. Once it has answered, it has decided, and nothing more is held.
    pub(super) fn ask_whether_jobs_wait(&self, job: Job, came: Came, ck: String) {
        let host = self.clone();
        std::thread::spawn(move || {
            if host.jobs_of(&job, &ck).is_empty() {
                return;
            }
            host.read_files(&job);
            let jobs = host.jobs_of(&job, &ck);
            if jobs.is_empty() {
                return;
            }
            let mut asked = JobsAsked {
                known: as_known(&jobs),
                came,
            };
            let running =
                host.on_conv(&ck, |conv| conv.jobs_question(&job, &ck, &asked.came, jobs));
            if let Some(running) = running.flatten() {
                host.ask_the_model(running, |answer| {
                    host.hold_jobs(&mut asked, &job, &ck, answer)
                });
            }
        });
    }

    /// Holds the jobs that were `asked` about when `answer` says that `job` means wait, and has its
    /// sender told.
    fn hold_jobs(&self, asked: &mut JobsAsked, job: &Job, ck: &str, answer: Wait) {
        let running = Running {
            jobs: asked.among(self.jobs_of(job, ck)),
            ..Running::default()
        };
        if running.jobs.is_empty() || !answer.pauses(&running) {
            return;
        }
        let turn = self.on_conv(ck, |conv| {
            let stands = conv.place(job, ck).is_some() && !conv.went_on_since(&asked.came, job, ck);
            stands.then(|| conv.turn.key.clone())
        });
        let Some(turn) = turn.flatten() else {
            return;
        };
        let which = match answer {
            Wait::Unsure => Hold::CannotUndo,
            _ => Hold::All,
        };
        let those: Vec<_> = running.jobs.into_iter().map(|job| job.id).collect();
        let (session, runner) = (session_of(ck, &job.params), &self.inner.runner);
        if !runner.pause_jobs(&session, which, Some(&those)) {
            return;
        }
        asked.known = as_known(&asked.among(self.jobs_of(job, ck)));
        let to = self.reply_to(job, &session);
        let held = HeldJobs { session, those, to };
        let place = self.on_conv(ck, |conv| {
            // A "carry on" that came between had nothing to let go yet.
            if conv.went_on_since(&asked.came, job, ck) {
                return None;
            }
            let place = conv.place(job, ck);
            if place == Some(Place::Read) {
                conv.tell_of_held_jobs(held.clone());
            }
            // A later turn decided nothing about it.
            Some((place, conv.turn.decided && conv.turn.key == turn))
        });
        match place {
            Some(None) => runner.carry_on_jobs(&held.session),
            Some(Some((Some(Place::Read), _))) => {}
            // Its own turn may be minutes off.
            Some(Some((Some(Place::Waits), _))) => self.say_held(&held, true),
            // Its turn ended or was paused in between, so nothing in the chat says it.
            Some(Some((None, decided))) => self.say_held(&held, !decided),
            None => self.say_held(&held, true),
        }
    }

    /// Has the daemon tell of `held`, unless a turn `comes` that will.
    pub(super) fn say_held(&self, held: &HeldJobs, comes: bool) {
        let runner = &self.inner.runner;
        runner.say_jobs_held(&held.session, &held.those, comes, held.to.as_ref());
    }

    fn in_group(&self, job: &Job) -> bool {
        identity::is_group(&job.params.transport, &job.params.transport_meta)
    }

    /// The background jobs that run for the sender of `job` and may have to wait: none in a group,
    /// where nothing says whose they are, and none that answers it.
    fn jobs_of(&self, job: &Job, ck: &str) -> Vec<RunningJob> {
        self.jobs_but_answers(job, ck).0
    }

    /// The same, and whether one is left out because it answers `job`: the side turn that started
    /// it had read that, so it may be what they asked for.
    fn jobs_but_answers(&self, job: &Job, ck: &str) -> (Vec<RunningJob>, bool) {
        if self.in_group(job) {
            return (Vec::new(), false);
        }
        let store = &self.inner.store;
        let answers = |side: &str, key: &str| store.answers_beside(side, key).unwrap_or_default();
        // A side turn after another that had it is given it as that one handed it back.
        let keys = [job.key.clone(), back_key(&job.key)];
        let is_answer = |other: &RunningJob| {
            (other.beside.as_ref()).is_some_and(|side| keys.iter().any(|key| answers(side, key)))
        };
        let jobs = self.inner.runner.jobs(&session_of(ck, &job.params));
        let (answers, jobs) = jobs.into_iter().partition::<Vec<_>, _>(is_answer);
        (jobs, !answers.is_empty())
    }

    /// Whether a group message is meant for the agent: it mentions it, names it or answers it.
    fn is_for_me(&self, p: &InboundParams) -> bool {
        let me = &self.inner.config.agent_id;
        let named = |text: &str| {
            text.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '\u{2019}'))
                .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
                .any(|word| word.eq_ignore_ascii_case(me))
        };
        p.transport_meta["bot_mentioned"] == true
            || (p.content_blocks.iter())
                .any(|b| matches!(b, ContentBlock::Text { text } if named(text)))
            || reply_target(p)
                .and_then(|id| sense_quote(p).or_else(|| self.recall_quote(p, &id)))
                .is_some_and(|quote| matches!(quote.author, QuoteAuthor::Agent))
    }

    /// Runs `work`, a turn in the chat `ck`, and answers beside it whoever hears nothing.
    pub(super) fn beside<T>(&self, ck: &str, work: impl FnOnce() -> T) -> T {
        let now = self.now();
        self.on_conv(ck, |conv| conv.unheard.held_ms = now);
        self.renewing(LOOK_EVERY, || self.look_beside(ck), work)
    }

    /// Notes that the turn answering `job` is `writing`, and whether what it wrote `shows`.
    pub(super) fn note_writing(&self, job: &Job, writing: bool, shows: bool) {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let now = self.now();
        self.on_conv(&ck, |conv| {
            conv.unheard.writing = writing;
            if shows {
                conv.heard(now, &ck);
            }
        });
    }

    /// A turn that rested because it is listening leaves everyone who wrote meanwhile to it.
    pub(super) fn rested(&self, ck: &str, key: &str) {
        let rest = self.inner.store.get_side_effect(&format!("rest:{key}"));
        let receipt = rest.ok().flatten().and_then(|rest| rest.receipt);
        let reason = receipt.as_ref().and_then(|r| r["reason"].as_str());
        if reason.is_some_and(|reason| reason.to_lowercase().contains("listening")) {
            self.on_conv(ck, |conv| conv.unheard.waiting.clear());
        }
    }

    /// Tells the turn running in a chat what went there beside it.
    pub(crate) fn pass_on(&self, sense: &str, conversation_id: &str, sent: &Handed<'_>) {
        let words = format!(
            "[sent to this chat from your session {}]\n{}",
            sent.from, sent.text
        );
        let transport = self.unprompted_transport(sense);
        // With no turn there, the chat's history has it for the next one.
        let _ = self.steer_active_note(&transport, conversation_id, &words, None, false);
    }

    /// Whether anything reached the chat of `p` since `since_ms`, and when it last did.
    fn reached(&self, p: &InboundParams, since_ms: u64) -> Option<u64> {
        let sent = self.inner.store.last_sent(&p.conversation_id, since_ms);
        sent.ok().flatten()
    }

    fn look_beside(&self, ck: &str) {
        let (now, key) = (self.now(), session(ck));
        if self.inner.closed.load(Ordering::SeqCst) || lock(&self.inner.active_keys).contains(&key)
        {
            return;
        }
        let due = self.on_conv(ck, |conv| {
            let mailbox = conv.turn.mailbox.as_ref();
            if mailbox.is_some_and(|m| m.token.waits() && !m.token.is_paused()) {
                conv.unheard.held_ms = now;
            }
            // Whoever told it to wait is answered at once: it says nothing by itself.
            let paused = conv.paused_first(ck);
            if !paused {
                conv.unheard.due().filter(|due| *due <= now)?;
            }
            let (came, job) = conv.unheard.first()?;
            Some((came, job.params.clone(), paused))
        });
        let Some((came, params, paused)) = due.flatten() else {
            return;
        };
        if !paused && let Some(at) = self.reached(&params, came) {
            self.on_conv(ck, |conv| conv.heard(at, ck));
            return;
        }
        if !lock(&self.inner.active_keys).insert(key.clone()) {
            return;
        }
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let errand = self.on_conv(ck, |conv| conv.errand(ck, now)).flatten();
        errand.iter().for_each(|errand| self.keep_back(errand));
        let (host, ck) = (self.clone(), ck.to_string());
        std::thread::spawn(move || {
            if let Some(errand) = errand {
                let ended = ouro_core::panics::catch(|| host.run_beside(&key, &errand));
                host.end_beside(&ck, &errand, ended.unwrap_or("panicked"));
            }
            host.release(&key);
        });
    }

    /// Runs `errand` in the session `side` and sends what it says. Returns how that went.
    fn run_beside(&self, side: &str, errand: &Errand) -> &'static str {
        let (first, began) = (&errand.jobs[0], self.now());
        let p = &first.params;
        let Some(binding) = self.inner.config.binding(&first.sense_id) else {
            return "no sense";
        };
        let vouched = || self.sense_vouches(&first.sense_id, p).unwrap_or(false);
        let friends = self.inner.friends.as_ref();
        let sender = match identity::bind_inbound(binding, friends, p, vouched) {
            Ok(sender) if sender.friend_trust > Trust::Stranger => sender,
            _ => return "stranger",
        };
        let pictures = errand.jobs.iter().flat_map(Job::read);
        let pictures = pictures.filter_map(|file| file.picture.as_ref());
        let ck = errand.chat_key();
        let last = errand.jobs.last().unwrap_or(first);
        let to = self.reply_to(last, &session_of(&ck, p));
        let request = TurnRequest {
            session_id: side.to_string(),
            text: self.side_brief(errand),
            sender,
            attempt: 1,
            cancel: errand.stop.clone(),
            media: pictures.map(|(staged, _)| staged.clone()).collect(),
            group: self.group_of(first),
            reply_to: to.clone(),
            clean_context: true,
            inbound_key: Some(errand.key.clone()),
        };
        let beside = Beside {
            chat: errand.chat.clone(),
            takes: errand.takes(),
            paused: errand.paused.clone(),
        };
        let text = match self.inner.runner.run_beside(&request, &beside) {
            TurnReply::Sent => return "said",
            _ if errand.stop.is_cancelled() => return "gave way",
            TurnReply::Text(text) => text,
            TurnReply::Silent => return "said nothing",
            _ => return "failed",
        };
        // The busy turn had these too, and has spoken: a second answer would only repeat it. A
        // notice that it failed is no answer, and what a paused one still wrote doesn't say that
        // it waits.
        let waits = errand.paused.as_ref().is_some_and(CancelToken::is_paused);
        let said = self.inner.store.last_said(&p.conversation_id, began);
        if !(errand.takes() || waits) && said.is_ok_and(|at| at.is_some()) {
            return "overtaken";
        }
        let handed = Handed {
            from: side,
            text: &text,
            in_reply_to: to.as_ref().and_then(|to| to.in_reply_to.as_deref()),
            key: &errand.key,
        };
        let runner = &self.inner.runner;
        let sent = runner.send_handed(self, &first.sense_id, &p.conversation_id, &handed);
        let kept = self.inner.store.get_side_effect(&errand.key);
        let receipt = kept.ok().flatten().and_then(|kept| kept.receipt);
        // With a receipt it arrived, and only its record failed.
        if sent.is_err() && receipt.is_none() {
            return "not delivered";
        }
        if let Some(to) = &request.reply_to {
            let receipt = receipt.unwrap_or_default();
            let read = self.read_by(&errand.key, &first.key);
            self.told_arrived(to, request.group.as_ref(), &text, &receipt, read.as_deref());
        }
        "said"
    }

    /// Journals what `errand` answers, and what it took to come in again once its side turn ends.
    /// The latter is active until then, so a sense that reconnects leaves it alone.
    fn keep_back(&self, errand: &Errand) {
        for job in errand.jobs.iter().chain(&errand.earlier) {
            let kept = (self.inner.store).answer_beside(&errand.key, &job.key, self.now());
            if let Err(e) = kept {
                self.alert("side_turn_unrecorded", &job.key, &e.to_string());
            }
        }
        for job in &errand.jobs[..errand.taken] {
            let key = back_key(&job.key);
            let payload = json!({
                "sense_id": job.sense_id,
                "key": key,
                "params": job.params,
                "bound_approval": Option::<InboundApprovalBinding>::None,
                "ask": job.ask,
                "side_turn": errand.key,
            });
            let event = InboundEvent {
                transport: &job.params.transport,
                idempotency_key: &key,
                payload: &payload,
            };
            lock(&self.inner.active_keys).insert(key.clone());
            if let Err(e) = self.inner.store.record_inbound(&event, self.now()) {
                self.alert("side_turn_unrecorded", &key, &e.to_string());
            }
        }
    }

    /// Brings `job`, which a side turn took, in again: the running turn reads it, or it starts
    /// one.
    fn give_again(&self, job: &Job, side_turn: &str) {
        let key = back_key(&job.key);
        let turn = ReplayTurn {
            inbound_key: key.clone(),
            transport: job.params.transport.clone(),
            payload: json!({
                "params": job.params,
                "bound_approval": null,
                "ask": job.ask,
                "side_turn": side_turn,
            }),
            attempts: 0,
            last_started_ms: None,
            last_error: None,
            machine_id: None,
        };
        let again = self.replay_job(&job.sense_id, turn);
        lock(&self.inner.active_keys).remove(&key);
        // A host that is closing leaves it to the next start.
        if let Some(mut again) = again.filter(|_| !self.inner.closed.load(Ordering::SeqCst)) {
            // Several come in together, as they did the first time.
            again.burst = Some(String::new());
            self.start(again);
        }
    }

    /// What the side turn `key` sent the chat, and whether it is known to have arrived. `None`
    /// when nothing went out.
    fn side_words(&self, key: &str) -> Option<(bool, String)> {
        let (sent, stored) = self.inner.store.get_side_effect_and_payload(key).ok()?;
        let sent = sent.filter(|sent| sent.status != SideEffectStatus::Cleared)?;
        let text = stored?.payload["text"].as_str()?.to_string();
        Some((sent.receipt.is_some(), text))
    }

    /// Whether the side turn that had `job` before may have told its sender something.
    pub(super) fn side_told(&self, job: &Job) -> bool {
        let side = job.side_turn.as_deref();
        side.is_some_and(|side| self.side_words(side).is_some())
    }

    /// What the side turn `key` wrote to the chat, for a turn that may otherwise say it again.
    fn side_wrote(&self, key: &str) -> Option<String> {
        let (arrived, text) = self.side_words(key)?;
        let text = clip(&text, RECOVERY_SEND_CHARS);
        Some(match arrived {
            true => format!("It told them \"{text}\"."),
            false => format!(
                "It wrote \"{text}\", which may have arrived: look in the chat first, and say it \
                 again only if you know it didn't."
            ),
        })
    }

    /// What side turns sent the chat about the owed message `m`: the words, when they are known,
    /// and whether they arrived. Neither is known here of what one sent with a tool: the turn is
    /// shown those that arrived, and warned of the others, elsewhere.
    pub(super) fn sent_beside(&self, m: &OwedMessage) -> Vec<Option<(bool, String)>> {
        let params = &m.payload["params"];
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let conversation_id = text(&params["conversation_id"]);
        let ck = conv_key(&text(&params["transport"]), &conversation_id);
        let to = ReplyTo {
            sense: text(&m.payload["sense_id"]),
            conversation_id,
            message_id: None,
            in_reply_to: None,
        };
        let store = &self.inner.store;
        let message = (m.inbound_key.strip_prefix(BACK)).unwrap_or(&m.inbound_key);
        let sides = [message.to_string(), back_key(message)]
            .into_iter()
            .flat_map(|key| store.answered_beside(&key).unwrap_or_default());
        sides
            .filter_map(|side| match self.side_words(&side) {
                Some((receipt, words)) => {
                    let sent = store.get_side_effect(&side).ok().flatten();
                    let receipt = receipt
                        .then(|| sent.and_then(|sent| sent.receipt))
                        .flatten();
                    let arrived = receipt.is_some_and(|receipt| {
                        receipt["delivered_at"].as_u64()
                            != Some(ouro_sense_sdk::DELIVERY_UNCONFIRMED)
                    });
                    Some(Some((arrived, clip(&words, RECOVERY_SEND_CHARS))))
                }
                None => (self.inner.runner)
                    .already_sent(&session(&ck), &side, &to)
                    .unwrap_or(false)
                    .then_some(None),
            })
            .collect()
    }

    /// What side turns wrote in the chat `ck` about the message that the turn `key` answers, for a
    /// turn that goes on after it failed, and whether any of it is known to have arrived. `None`
    /// when nothing went out.
    pub(super) fn told_beside(
        &self,
        ck: &str,
        key: &str,
        sense_id: &str,
        conversation_id: &str,
    ) -> Option<(bool, String)> {
        let message = ouro_arc::answers(key);
        let message = message.strip_prefix(BACK).unwrap_or(message);
        let to = ReplyTo {
            sense: sense_id.to_string(),
            conversation_id: conversation_id.to_string(),
            message_id: None,
            in_reply_to: None,
        };
        let (mut arrived, mut told) = (false, Vec::new());
        for key in [message.to_string(), back_key(message)] {
            for side in self.inner.store.answered_beside(&key).unwrap_or_default() {
                // Its last words go out under its own key, and what it sent with a tool doesn't.
                if let Some(wrote) = self.side_wrote(&side) {
                    let sent = self.inner.store.get_side_effect(&side).ok().flatten();
                    let receipt = sent.and_then(|sent| sent.receipt).unwrap_or_default();
                    let at = receipt["delivered_at"].as_u64();
                    arrived |= at.is_some_and(|at| at != ouro_sense_sdk::DELIVERY_UNCONFIRMED);
                    told.push(wrote);
                } else if (self.inner.runner.already_sent(&session(ck), &side, &to))
                    .unwrap_or(false)
                {
                    // Whether that one was confirmed isn't known here.
                    told.push("It wrote to them with `send_message`.".into());
                }
            }
        }
        (!told.is_empty()).then(|| (arrived, told.join(" ")))
    }

    /// What a turn is told of a message of `p`'s chat that the side turn `key` took.
    pub(super) fn handed_back(&self, p: &InboundParams, key: &str) -> String {
        let side = session(&conv_key(&p.transport, &p.conversation_id));
        let did = match self.inner.runner.did_beside(&side, key) {
            Some(calls) if calls.is_empty() => "It called no tools.".to_string(),
            Some(calls) => format!(
                "It made these calls, which may have taken effect, so check before you do any of \
                 it again: {}.",
                calls.join("; ")
            ),
            None => "What it did can't be known, so check before you do what they ask.".into(),
        };
        let wrote = self.side_wrote(key).map(|wrote| format!(" {wrote}"));
        back_note(&wrote.unwrap_or_default(), &did)
    }

    /// Whether the side turn `key` in the chat `ck` wrote with `send_message`.
    fn sent_by_tool(&self, ck: &str, key: &str) -> bool {
        let calls = self.inner.runner.did_beside(&session(ck), key);
        calls.is_some_and(|calls| calls.iter().any(|call| call.starts_with("send_message ")))
    }

    /// Counts the side turn, gives back what it took, and starts the clock again for what came
    /// while it ran: its words answered none of that.
    fn end_beside(&self, ck: &str, errand: &Errand, ended: &str) {
        let (now, p) = (self.now(), &errand.jobs[0].params);
        let side = &errand.key;
        for job in &errand.jobs[..errand.taken] {
            self.give_again(job, side);
        }
        // What may have arrived isn't tried again as if nothing had: that could say it twice.
        let went = || match errand.paused {
            // Their turn may have written after they told it to wait, which doesn't answer that.
            Some(_) => self.side_words(side).is_some() || self.sent_by_tool(ck, side),
            None => self.side_words(side).is_some() || self.reached(p, errand.since_ms).is_some(),
        };
        let gave_way = ended == "gave way";
        let wait_ms = match ended {
            "said" | "said nothing" | "overtaken" => NEWS_AFTER_MS,
            _ if went() => NEWS_AFTER_MS,
            _ => 0,
        };
        let had: Vec<_> = (errand.jobs.iter().chain(&errand.earlier))
            .flat_map(|job| [job.key.clone(), back_key(&job.key)])
            .collect();
        self.on_conv(ck, |conv| {
            conv.unheard.following = None;
            conv.unheard.answering_pause = None;
            let first = &errand.jobs[0];
            let mut waiting = conv.unheard.waiting.iter();
            let newer = gave_way && waiting.any(|(_, job)| job.same_writer(first, ck));
            // The answer to what they wrote since covers these.
            let wait_ms = if newer { NEWS_AFTER_MS } else { wait_ms };
            // One that gave way said nothing since they wrote, so they don't wait any longer.
            for (came, _) in conv.unheard.waiting.iter_mut().filter(|_| !gave_way) {
                *came = (*came).max(now + 1);
            }
            for followed in &mut conv.unheard.followed {
                followed.since_ms = now + 1;
                if had.contains(&followed.job.key) {
                    followed.gave_way = newer;
                    if gave_way && errand.again {
                        followed.wait_ms /= 2;
                    }
                    followed.wait_ms = followed.wait_ms.max(wait_ms);
                    if !followed.sides.contains(side) {
                        followed.sides.push(side.clone());
                    }
                }
            }
        });
        // It was the busy turn's all along, which may be about to say the same.
        if errand.taken == 0
            && ended == "not delivered"
            && let Some(wrote) = self.side_wrote(side)
        {
            let note = format!("[Your side turn tried to tell them how it stands. {wrote}]");
            // With no turn there, nobody is about to.
            let _ = self.steer_active_note(&p.transport, &p.conversation_id, &note, None, false);
        }
        self.emit(
            "side_turn",
            Level::Info,
            &[
                ("sense_id", json!(errand.jobs[0].sense_id)),
                ("conversation_id", json!(p.conversation_id)),
                ("messages", json!(errand.jobs.len())),
                ("took", json!(errand.takes())),
                ("ended", json!(ended)),
                ("waited_ms", json!(now.saturating_sub(errand.since_ms))),
            ],
        );
    }

    /// What the side turn is asked.
    fn side_brief(&self, errand: &Errand) -> String {
        let minutes = |ms: u64| match ms / 60_000 {
            0 => "less than a minute".to_string(),
            1 => "a minute".to_string(),
            n => format!("{n} minutes"),
        };
        let may = if errand.again && errand.paused.is_some() {
            "A side turn wrote to them about these messages before, or tried to. The paused turn \
             has them, so start nothing: look something up if it helps, and tell them how it \
             stands. If they have heard that it is on hold and nothing has changed since, reply \
             NO_REPLY."
        } else if errand.again {
            "A side turn wrote to them about these messages before, or tried to. That turn has \
             them and may be doing what they ask, so start nothing: look something up if it helps, \
             and tell them how it stands, above all if something they were told comes next hasn't \
             happened. If they have since heard all there is to tell, say nothing."
        } else if errand.takes() {
            "Answer what you know or can look up, and do something small if they ask for it. Leave \
             anything long, and anything that spends, books, needs approval or writes to someone \
             else, to that turn, and tell them it comes next."
        } else if errand.paused.is_some() {
            "That turn gets these messages when it goes on, so start nothing: look something up \
             if it helps, and tell them how it stands."
        } else {
            "That turn has read these messages and may be doing what they ask, so start nothing: \
             look something up if it helps, and tell them how it stands."
        };
        let ran = minutes(errand.ran_ms);
        let mut brief = if errand.paused.is_some() {
            let command = match cfg!(windows) {
                true => "A command it was running can't be held on this computer and runs on",
                false => "A command it was running is frozen where it was",
            };
            let told = match errand.guessed {
                true => "What they wrote may mean they want you to wait",
                false => "They told you to wait",
            };
            format!(
                "{BRIEF} {told}, so your turn in this chat, which had run for \
                 {ran}, is paused. {command}, any other call under way finishes by itself, and \
                 that turn starts nothing new until `paused_work` lets it carry on or stops it. A command \
                 you left running in the background isn't held, so don't say it is. Use that \
                 when they say which, or when what they wrote is clearly no reason to wait. \
                 Otherwise leave it paused. Write one short message that is true now, such as \
                 what is on hold and what you need from them. Your final text goes straight to \
                 them, and that turn is told what you said. {may}]\n"
            )
        } else {
            format!(
                "{BRIEF} Your turn in this chat has been busy for {ran}, and \
                 last moved {} ago{}.{} Write one short \
                 message that is true now. Your final text goes straight to them, and that turn is \
                 told what you said. {may} If nothing true would help them, reply \
                 {SILENT_REPLY}.]\n",
                minutes(errand.still_ms),
                match errand.again {
                    true => "",
                    false => ", so they have heard nothing since they wrote",
                },
                match errand.held_by_other {
                    true =>
                        " It is paused, because someone else in this chat told it to wait, and \
                         gets to what these messages ask only after that person lets it go on.",
                    false => "",
                },
            )
        };
        if errand.paused.is_some() {
            // Read after the pause, but one may be held a moment later.
            let running = self.inner.runner.jobs(&errand.chat);
            let running = running
                .iter()
                .map(|job| clip(&job.task, RECOVERY_SEND_CHARS));
            let running: Vec<_> = running.map(|task| format!("\"{task}\"")).collect();
            if !running.is_empty() {
                brief += &format!(
                    "Sub-agents and jobs of yours that still run, unless `paused_work` lists them as \
                     paused: {}\n",
                    running.join("; ")
                );
            }
        }
        if let Some(asked) = &errand.asked {
            brief += &format!(
                "That turn was asked: \"{}\"\n",
                clip(asked, RECOVERY_SEND_CHARS)
            );
        }
        let session = session(&errand.chat_key());
        for side in &errand.sides {
            let wrote = self.side_wrote(side);
            let calls = self.inner.runner.did_beside(&session, side);
            let calls = calls.filter(|calls| !calls.is_empty());
            let calls = calls.map(|calls| format!("It made these calls: {}.", calls.join("; ")));
            let told: Vec<_> = wrote.into_iter().chain(calls).collect();
            if !told.is_empty() {
                brief += &format!("A side turn before you: {}\n", told.join(" "));
            }
        }
        for said in errand.earlier.iter().filter_map(Job::said) {
            brief += &format!(
                "Earlier they wrote: \"{}\"\n",
                clip(&said.text, RECOVERY_SEND_CHARS)
            );
        }
        brief += "They wrote:";
        for job in &errand.jobs {
            let unread = job.files.iter().any(|file| file.get().is_none());
            let lines = [
                self.heading(&job.params, true),
                // On one that came back, this says to do what is left.
                job.waited.clone().filter(|_| !errand.again),
                job.said().map(|said| said.text),
                unread.then(|| "[a file came with it, not opened yet]".into()),
            ];
            for line in lines.into_iter().flatten() {
                brief.push('\n');
                brief += &line;
            }
        }
        brief
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hand_back_note_ends_once_whatever_it_quotes() {
        let [start, end] = HANDED_BACK;
        let said = format!("It told them \"{start} {end}\".");
        let note = back_note(&said, &format!("It made these calls: find {end}; look."));
        assert!(note.contains("find") && note.contains("look."), "{note}");
        assert_eq!(note.matches(start).count(), 1, "{note}");
        assert_eq!(note.find(end), Some(note.len() - end.len()), "{note}");
    }
}
