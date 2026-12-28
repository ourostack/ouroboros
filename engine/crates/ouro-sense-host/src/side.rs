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

use super::*;
use crate::control::WaitWord;
use crate::runner::{Beside, DECIDE_WITHIN, Hold, Running, RunningJob, SILENT_REPLY, Wait};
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

/// What a chat's turn owes a word.
#[derive(Default)]
pub(super) struct Unheard {
    /// The messages nothing has reached the chat since, with when each came, oldest first.
    pub(super) waiting: Vec<(u64, Job)>,
    /// Whether the turn is writing something nobody sees yet.
    writing: bool,
    /// When the turn last started, or last waited for a model that is out.
    held_ms: u64,
    /// How many side turns failed whoever told the turn to wait: ever, which keeps their keys
    /// apart, and since they last wrote. When the next may try.
    failed: u32,
    in_a_row: u32,
    again_ms: u64,
}

impl Unheard {
    /// `job` came at `now`, and is owed a word.
    pub(super) fn wrote(&mut self, now: u64, job: Job) {
        self.waiting.push((now, job));
        (self.in_a_row, self.again_ms) = (0, 0);
    }

    /// The side turn for `jobs` failed while their turn is paused, so nothing else will answer
    /// them: another tries, each one after twice as long.
    fn try_again(&mut self, now: u64, jobs: &[Job]) {
        let jobs = jobs.iter().map(|job| (now, job.clone()));
        self.waiting.splice(0..0, jobs);
        self.again_ms =
            now.saturating_add(ANSWER_AFTER_MS.saturating_mul(1 << self.in_a_row.min(9)));
        self.failed += 1;
        self.in_a_row += 1;
    }

    fn due(&self) -> Option<u64> {
        let ((first, _), (last, _)) = (self.waiting.first()?, self.waiting.last()?);
        let said_all = (last + ANSWER_AFTER_MS).min(first + ONE_THOUGHT_MS);
        let more = if self.writing { A_MOMENT_MS } else { 0 };
        Some((said_all + more).max(self.held_ms + A_MOMENT_MS))
    }
}

/// What a side turn is started with.
struct Errand {
    /// The messages it answers, all from one person.
    jobs: Vec<Job>,
    /// When the first came, and when this side turn began.
    since_ms: u64,
    began_ms: u64,
    /// Those of them the busy turn hadn't read, up to the first it had, now marked as taken.
    /// One that an earlier side turn took and gave back isn't among them.
    taken: Vec<Job>,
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
    /// How many side turns failed them before this one.
    failed: u32,
}

impl Errand {
    /// Whether the busy turn has read none of them, so what they ask is the side turn's to do.
    fn takes(&self) -> bool {
        self.taken.len() == self.jobs.len()
    }

    /// The key of the side turn, and of the message it sends.
    fn key(&self) -> String {
        match self.failed {
            0 => format!("side:{}", self.jobs[0].key),
            n => format!("side:{}:{n}", self.jobs[0].key),
        }
    }
}

impl Job {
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
    /// Something reached the chat at `at`. It answers nobody whose turn is paused: they still have
    /// to hear that.
    fn heard(&mut self, at: u64, ck: &str) {
        let turn = &self.turn;
        (self.unheard.waiting)
            .retain(|(came, job)| *came > at || turn.paused_for(job, ck).is_some());
    }

    /// Whether the message `key` still waits to be read, and no side turn has it unless `taken`.
    fn unread(&mut self, key: &str, taken: bool) -> bool {
        let waits = |job: &Job| job.key == key && (taken || !job.taken());
        self.queue.iter().any(waits)
            || (self.turn.open_mailbox())
                .is_some_and(|mailbox| mailbox.unread().0.any(|job| waits(job)))
    }

    /// The turn that a message coming now comes during.
    pub(super) fn came_during(&self) -> Option<CameDuring> {
        let token = self.turn.mailbox.as_ref()?.token.clone();
        let went_on = token.went_on();
        Some(CameDuring { token, went_on })
    }

    /// What to ask the model about `job`, which `came` then, with these `jobs` running for the
    /// chat. `None` when they said to go on since, when nothing that runs is its sender's to stop,
    /// or their turn has read it. While that is paused, only what still runs beside it counts.
    fn question(
        &mut self,
        job: &Job,
        ck: &str,
        came: &Option<CameDuring>,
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
        let told_since =
            |came: &CameDuring| came.token.shares_mailbox(&token) && came.went_on != went_on;
        if came.as_ref().is_some_and(told_since) {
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
        let waiting = &mut self.unheard.waiting;
        if !asked.paused && unread && waiting.iter().all(|(_, waits)| waits.key != job.key) {
            waiting.push((now, job.clone()));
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

    /// Takes the message `key` for a side turn. False when another had taken it, `None` when the
    /// busy turn has read it.
    fn take(&mut self, key: &str) -> Option<bool> {
        if let Some(job) = self.queue.iter_mut().find(|job| job.key == key) {
            let first = !job.taken();
            job.take();
            return Some(first);
        }
        let (mut unread, token) = self.turn.open_mailbox()?.unread();
        let job = unread.find(|job| job.key == key)?;
        if job.taken() {
            return Some(false);
        }
        let (was, now) = job.take()?;
        token.reword(&was, &now).then_some(true)
    }

    /// The errand the oldest unanswered message starts, with every other its sender left.
    fn errand(&mut self, ck: &str, now_ms: u64) -> Option<Errand> {
        let (since_ms, first) = self.unheard.waiting.first()?.clone();
        let theirs = session_of(ck, &first.params);
        let (jobs, others) = std::mem::take(&mut self.unheard.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, job)| {
                job.sense_id == first.sense_id
                    && job.params.sender_external_id == first.params.sender_external_id
                    && session_of(ck, &job.params) == theirs
            });
        self.unheard.waiting = others;
        let jobs: Vec<Job> = jobs.into_iter().map(|(_, job)| job).collect();
        let paused = self.turn.paused_for(&jobs[0], ck);
        let taken = jobs
            .iter()
            .map_while(|job| Some((self.take(&job.key)?, job)));
        let taken = taken.filter(|(first, _)| *first);
        let taken = taken.map(|(_, job)| job.clone()).collect();
        let busy = self.snapshot(now_ms);
        let opening = &self.turn.opening;
        let asked = (jobs.iter().all(|job| job.key != opening.key))
            .then(|| opening.said())
            .flatten();
        Some(Errand {
            jobs,
            since_ms,
            began_ms: now_ms,
            taken,
            chat: busy.session_id,
            ran_ms: now_ms.saturating_sub(busy.started_ms),
            still_ms: busy.still_ms,
            asked: asked.map(|said| said.text),
            guessed: self.turn.guessed,
            paused,
            failed: self.unheard.failed,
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
            // A side turn has had it: the turn that has it now sees it through.
            && !job.key.starts_with(BACK)
            && !(job.is_late_file() || job.is_control() || job.is_bare_reaction())
            && self.reply_to(job, &session_of(ck, p)).is_some()
            && (!identity::is_group(&p.transport, &p.transport_meta) || self.is_for_me(p))
    }

    /// The [`WaitWord`] that `job`, a message the agent owes a word, is, when it is nothing more.
    pub(super) fn wait_word(&self, job: &Job) -> Option<WaitWord> {
        let said = job.said().filter(|_| job.files.is_empty())?;
        control::wait_word(&said.text, &self.inner.config.agent_id)
    }

    /// Tells the sub-agents of the chat of `p` the `word` its turn has `heard`, after the turn, so
    /// none it was starting is missed. A group's don't stop, since nothing says which of its people
    /// one is for, but the one its turn was starting did, so it goes on with the turn.
    pub(super) fn tell_jobs(&self, word: WaitWord, heard: bool, p: &InboundParams, ck: &str) {
        let (session, runner) = (session_of(ck, p), &self.inner.runner);
        let group = identity::is_group(&p.transport, &p.transport_meta);
        match word {
            WaitWord::Wait if !group => {
                runner.pause_jobs(&session, Hold::All);
            }
            WaitWord::GoOn if !group || heard => runner.carry_on_jobs(&session),
            _ => {}
        }
    }

    /// Pauses what runs for the sender of `job`, which `came` then and their busy turn hasn't read,
    /// when the model takes it to mean that. When the model can't tell, or takes too long, only what can't
    /// be undone pauses.
    pub(super) fn ask_whether_to_wait(&self, job: Job, came: Option<CameDuring>, ck: String) {
        let host = self.clone();
        std::thread::spawn(move || {
            // Outside the lock: a runner may read its store for them.
            let jobs = host.jobs_of(&job, &ck);
            let asked = host.on_conv(&ck, |conv| conv.question(&job, &ck, &came, jobs));
            let Some((mut question, running)) = asked.flatten() else {
                return;
            };
            let (tell, told) = std::sync::mpsc::channel();
            let runner = host.inner.runner.clone();
            std::thread::spawn(move || {
                let _ = tell.send(runner.should_wait(&running));
            });
            let mut decide = |answer| {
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
                    host.inner.runner.pause_jobs(&session, which);
                    // A "carry on" that came between the two pauses had nothing to let go yet.
                    let token = &question.token;
                    if token.went_on() != question.went_on && !token.is_paused() {
                        host.inner.runner.carry_on_jobs(&session);
                    }
                }
            };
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
        });
    }

    fn in_group(&self, job: &Job) -> bool {
        identity::is_group(&job.params.transport, &job.params.transport_meta)
    }

    /// The background jobs that run for the sender of `job`: none in a group, where nothing says
    /// whose they are.
    fn jobs_of(&self, job: &Job, ck: &str) -> Vec<RunningJob> {
        match self.in_group(job) {
            true => Vec::new(),
            false => self.inner.runner.jobs(&session_of(ck, &job.params)),
        }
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
            if conv.unheard.again_ms > now {
                return None;
            }
            // Whoever told it to wait is answered at once: it says nothing by itself.
            let paused = conv.paused_first(ck);
            if !paused {
                conv.unheard.due().filter(|due| *due <= now)?;
            }
            let (came, job) = conv.unheard.waiting.first()?;
            Some((*came, job.params.clone(), paused))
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
        let ck = conv_key(&p.transport, &p.conversation_id);
        let last = errand.jobs.last().unwrap_or(first);
        let to = self.reply_to(last, &session_of(&ck, p));
        let request = TurnRequest {
            session_id: side.to_string(),
            text: self.side_brief(errand),
            sender,
            attempt: 1,
            cancel: CancelToken::new(),
            media: pictures.map(|(staged, _)| staged.clone()).collect(),
            group: self.group_of(first),
            reply_to: to.clone(),
            clean_context: true,
            inbound_key: Some(errand.key()),
        };
        let beside = Beside {
            chat: errand.chat.clone(),
            takes: errand.takes(),
            paused: errand.paused.clone(),
        };
        let text = match self.inner.runner.run_beside(&request, &beside) {
            TurnReply::Text(text) => text,
            TurnReply::Sent => return "said",
            TurnReply::Silent => return "said nothing",
            _ => return "failed",
        };
        // The busy turn had these too, and has spoken: a second answer would only repeat it.
        if !errand.takes() && self.reached(p, began).is_some() {
            return "overtaken";
        }
        let handed = Handed {
            from: side,
            text: &text,
            in_reply_to: to.as_ref().and_then(|to| to.in_reply_to.as_deref()),
            key: &errand.key(),
        };
        let runner = &self.inner.runner;
        match runner.send_handed(self, &first.sense_id, &p.conversation_id, &handed) {
            Ok(()) => "said",
            // It arrived, and only its record failed.
            Err(_) if self.side_words(&errand.key()).is_some_and(|(at, _)| at) => "said",
            Err(_) => "not delivered",
        }
    }

    /// Journals what `errand` took, to come in again once its side turn ends. Active until then,
    /// so a sense that reconnects leaves it alone.
    fn keep_back(&self, errand: &Errand) {
        for job in &errand.taken {
            let key = back_key(&job.key);
            let payload = json!({
                "sense_id": job.sense_id,
                "key": key,
                "params": job.params,
                "bound_approval": Option::<InboundApprovalBinding>::None,
                "side_turn": errand.key(),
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
            payload: json!({"params": job.params, "bound_approval": null, "side_turn": side_turn}),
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

    /// Counts the side turn, gives back what it took, and starts the clock again for what came
    /// while it ran: its words answered none of that.
    fn end_beside(&self, ck: &str, errand: &Errand, ended: &str) {
        let (now, p) = (self.now(), &errand.jobs[0].params);
        // One that may have told them, by its answer or a `send_message`, isn't tried again.
        let sent = (self.inner.store).may_have_sent(&p.conversation_id, errand.began_ms);
        let failed =
            matches!(ended, "failed" | "panicked" | "not delivered") && !sent.unwrap_or(true);
        self.on_conv(ck, |conv| {
            for (came, _) in &mut conv.unheard.waiting {
                *came = (*came).max(now + 1);
            }
            if failed && conv.turn.paused_for(&errand.jobs[0], ck).is_some() {
                conv.unheard.try_again(now + 1, &errand.jobs);
            } else {
                conv.unheard.in_a_row = 0;
            }
        });
        let side = errand.key();
        for job in &errand.taken {
            self.give_again(job, &side);
        }
        // It was the busy turn's all along, which may be about to say the same.
        if errand.taken.is_empty()
            && ended == "not delivered"
            && let Some(wrote) = self.side_wrote(&side)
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
        let may = if errand.takes() {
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
                 nothing new starts until `paused_work` lets it carry on or stops it. A command \
                 you left running in the background isn't held, so don't say it is. Use that \
                 when they say which, or when what they wrote is clearly no reason to wait. \
                 Otherwise leave it paused. Write one short message that is true now, such as \
                 what is on hold and what you need from them. Your final text goes straight to \
                 them, and that turn is told what you said. {may}]\n"
            )
        } else {
            format!(
                "{BRIEF} Your turn in this chat has been busy for {ran}, and \
                 last moved {} ago, so they have heard nothing since they wrote. Write one short \
                 message that is true now. Your final text goes straight to them, and that turn is \
                 told what you said. {may} If nothing true would help them, reply \
                 {SILENT_REPLY}.]\n",
                minutes(errand.still_ms),
            )
        };
        if let Some(asked) = &errand.asked {
            brief += &format!(
                "That turn was asked: \"{}\"\n",
                clip(asked, RECOVERY_SEND_CHARS)
            );
        }
        brief += "They wrote:";
        for job in &errand.jobs {
            let unread = job.files.iter().any(|file| file.get().is_none());
            let lines = [
                self.heading(&job.params, true),
                job.waited.clone(),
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
