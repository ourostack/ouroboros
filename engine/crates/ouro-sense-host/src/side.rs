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
//! A side turn that is still getting ready gives way to a newer message from the same person. What
//! it was to answer is kept ([`Unheard::parked`]), and once they have said it all one side turn
//! answers all of it. That one doesn't give way, so whoever keeps writing is still answered.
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
//! when the busy turn is over.

use super::*;
use crate::runner::{Beside, SILENT_REPLY};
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

/// How a side turn ended that stopped for a newer message, or because its turn was over.
const GAVE_WAY: &str = "gave way";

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
    /// A side turn that may still give way before its first model call.
    preparing: Option<(Job, CancelToken)>,
    /// One that gave way before it did anything, for the next to answer with the newer message.
    parked: Option<Errand>,
    /// Whether a turn is running that people are answered beside.
    watched: bool,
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
        if let Some((first, stop)) = &self.preparing
            && first.same_sender(&job)
        {
            stop.give_way_before_work();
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

    /// Something reached the chat at `at`.
    fn heard(&mut self, at: u64) {
        self.waiting.retain(|(came, _)| *came > at);
        if let Some(parked) = self.parked.as_mut().filter(|p| p.since_ms <= at) {
            parked.heard = true;
        }
        // What they heard may not have been about it, so its sender still hears how it stands.
        for followed in &mut self.followed {
            followed.since_ms = followed.since_ms.max(at + 1);
        }
    }

    fn due(&self) -> Option<u64> {
        let said_all = self.waiting.first().zip(self.waiting.last());
        let parked = self.parked.as_ref().map_or(u64::MAX, |p| p.since_ms);
        let said_all = said_all.map(|((first, _), (last, _))| {
            (last + ANSWER_AFTER_MS).min(parked.min(*first) + ONE_THOUGHT_MS)
        });
        let news = self.followed.iter().map(Followed::due).min();
        let more = if self.writing { A_MOMENT_MS } else { 0 };
        // Whoever wrote just now comes first, once they have said it all.
        let due = said_all.or(news)? + more;
        Some(due.max(self.held_ms + A_MOMENT_MS))
    }

    /// The message a side turn would answer first, and since when nothing has reached the chat.
    fn first(&self) -> Option<(u64, &Job)> {
        if let Some(parked) = &self.parked {
            return Some((parked.since_ms, &parked.jobs[0]));
        }
        let waiting = self.waiting.first().map(|(came, job)| (*came, job));
        waiting.or_else(|| {
            let next = self.followed.iter().min_by_key(|followed| followed.due())?;
            Some((next.since_ms, &next.job))
        })
    }

    /// The parked errand, once no newer message is left to answer with it, or its sender has heard
    /// something since.
    fn let_go(&mut self) -> Option<Errand> {
        let parked = self.parked.as_ref()?;
        let newer = |(_, job): &(u64, Job)| parked.jobs[0].same_sender(job);
        if !parked.heard && self.waiting.iter().any(newer) {
            return None;
        }
        self.parked.take()
    }
}

/// What a side turn is started with.
struct Errand {
    key: String,
    /// Whether a side turn was on them before, so it only says how they stand.
    again: bool,
    /// Whether it gave way once, before it did anything. It doesn't a second time.
    carried: bool,
    /// Whether something reached its sender while it was parked.
    heard: bool,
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
    /// Whether `other` is from the same person, in the same chat and session.
    fn same_sender(&self, other: &Job) -> bool {
        let (p, q) = (&self.params, &other.params);
        let ck = conv_key(&p.transport, &p.conversation_id);
        self.sense_id == other.sense_id
            && p.transport == q.transport
            && p.conversation_id == q.conversation_id
            && p.sender_external_id == q.sender_external_id
            && session_of(&ck, p) == session_of(&ck, q)
    }

    /// Marks it as taken by a side turn, for whichever turn reads it. Returns the words it steered
    /// with, and those it does now.
    fn take(&mut self) -> Option<(String, String)> {
        let waited = self.waited.take();
        self.waited = Some(waited.map_or(TAKEN.into(), |line| format!("{TAKEN}\n{line}")));
        let was = self.steer.clone()?;
        let now = format!("{TAKEN}\n{was}");
        self.steer = Some(now.clone());
        Some((was, now))
    }
}

impl Mailbox {
    /// The messages the turn hasn't read yet, and its control handle.
    fn unread(&mut self) -> (impl Iterator<Item = &mut Job>, &CancelToken) {
        let read = (self.steers.len()).saturating_sub(self.token.steering_len());
        (self.steers.iter_mut().skip(read).flatten(), &self.token)
    }
}

impl Conv {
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

    /// The errand the oldest unanswered message starts, with every other its sender left. One that
    /// was parked goes on, with what its sender wrote since.
    fn errand(&mut self, now_ms: u64) -> Option<Errand> {
        let (since_ms, first) = self.unheard.first()?;
        let first = first.clone();
        let parked = self.unheard.parked.take();
        let carried = parked.is_some();
        let again = !carried && self.unheard.waiting.is_empty();
        let same = |job: &Job| first.same_sender(job);
        let (newer, others) = std::mem::take(&mut self.unheard.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, job)| same(job));
        self.unheard.waiting = others;
        let newer: Vec<Job> = newer.into_iter().map(|(_, job)| job).collect();
        let (mut jobs, had) = parked.map_or_else(Default::default, |p| (p.jobs, p.taken));
        // Only the first of them can be taken, so one the busy turn has read ends that.
        let more = match had == jobs.len() {
            true => newer.iter().take_while(|job| self.take(&job.key)).count(),
            false => 0,
        };
        // What it takes is followed once it comes back.
        for job in &newer[more..] {
            (self.unheard).follow(job.clone(), ANSWER_AFTER_MS, now_ms);
        }
        let taken = had + more;
        jobs.extend(newer);
        let key = side_key(&first.key, again.then_some(now_ms));
        let (mut sides, stop) = (Vec::new(), CancelToken::new());
        // Whoever keeps writing would otherwise never be answered.
        self.unheard.preparing = (!carried).then(|| (first.clone(), stop.clone()));
        if again {
            self.unheard.following = Some((first.key.clone(), stop.clone()));
            // One word covers all of theirs, and each such word is a message of its own.
            for followed in &mut self.unheard.followed {
                if same(&followed.job) {
                    followed.wait_ms *= 2;
                    jobs.push(followed.job.clone());
                    for side in &followed.sides {
                        if !sides.contains(side) {
                            sides.push(side.clone());
                        }
                    }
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
            carried,
            heard: false,
            jobs,
            sides,
            stop,
            since_ms,
            taken,
            chat: busy.session_id,
            ran_ms: now_ms.saturating_sub(busy.started_ms),
            still_ms: busy.still_ms,
            asked: asked.map(|said| said.text),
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

/// The running turn that people are answered beside. What is parked goes back when it ends.
struct Watch<'a> {
    host: &'a Host,
    ck: &'a str,
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let parked = self.host.on_conv(self.ck, |conv| {
            conv.unheard.watched = false;
            conv.unheard.parked.take()
        });
        if let Some(errand) = parked.flatten() {
            self.host.end_beside(self.ck, &errand, GAVE_WAY);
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
        self.on_conv(ck, |conv| {
            conv.unheard.held_ms = now;
            conv.unheard.watched = true;
        });
        // Dropped once nothing looks at the chat any more, even after a panic.
        let _watch = Watch { host: self, ck };
        self.renewing(LOOK_EVERY, || self.look_beside(ck), work)
    }

    /// Notes that the turn answering `job` is `writing`, and whether what it wrote `shows`.
    pub(super) fn note_writing(&self, job: &Job, writing: bool, shows: bool) {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let now = self.now();
        self.on_conv(&ck, |conv| {
            conv.unheard.writing = writing;
            if shows {
                conv.unheard.heard(now);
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
        let parked = self.on_conv(ck, |conv| conv.unheard.let_go());
        if let Some(errand) = parked.flatten() {
            self.end_beside(ck, &errand, GAVE_WAY);
            return;
        }
        let due = self.on_conv(ck, |conv| {
            let mailbox = conv.turn.mailbox.as_ref();
            if mailbox.is_some_and(|m| m.token.waits()) {
                conv.unheard.held_ms = now;
            }
            conv.unheard.due().filter(|due| *due <= now)?;
            let (came, job) = conv.unheard.first()?;
            Some((came, job.params.clone()))
        });
        let Some((came, params)) = due.flatten() else {
            return;
        };
        if let Some(at) = self.reached(&params, came) {
            self.on_conv(ck, |conv| conv.unheard.heard(at));
            return;
        }
        if !lock(&self.inner.active_keys).insert(key.clone()) {
            return;
        }
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let errand = self.on_conv(ck, |conv| conv.errand(now)).flatten();
        errand.iter().for_each(|errand| self.keep_back(errand));
        let (host, ck) = (self.clone(), ck.to_string());
        std::thread::spawn(move || {
            if let Some(errand) = errand {
                let ended = ouro_core::panics::catch(|| host.run_beside(&key, &errand));
                match ended.unwrap_or("panicked") {
                    GAVE_WAY if !errand.again && errand.stop.has_given_way() => {
                        host.park(&ck, errand)
                    }
                    ended => host.end_beside(&ck, &errand, ended),
                }
            }
            host.release(&key);
        });
    }

    /// Keeps `errand`, which gave way before it did anything, for the side turn that answers the
    /// newer message too. With no turn left to be beside, it is over.
    fn park(&self, ck: &str, errand: Errand) {
        let noted = (self.inner.store).mark_unstarted(&errand.key, true, self.now());
        if let Err(e) = noted {
            self.alert("side_turn_unrecorded", &errand.key, &e.to_string());
        }
        let mut errand = Some(errand);
        self.on_conv(ck, |conv| {
            if conv.unheard.watched {
                conv.unheard.preparing = None;
                conv.unheard.parked = errand.take();
            }
        });
        if let Some(errand) = errand {
            self.end_beside(ck, &errand, GAVE_WAY);
        }
    }

    /// Runs `errand` in the session `side` and sends what it says. Returns how that went.
    fn run_beside(&self, side: &str, errand: &Errand) -> &'static str {
        let (first, began) = (&errand.jobs[0], self.now());
        // It may do something now, so a crash from here on must not leave word that it didn't.
        if errand.carried
            && let Err(e) = (self.inner.store).mark_unstarted(&errand.key, false, began)
        {
            self.alert("side_turn_unrecorded", &errand.key, &e.to_string());
            return "failed";
        }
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
        };
        let text = match self.inner.runner.run_beside(&request, &beside) {
            TurnReply::Sent => return "said",
            _ if errand.stop.is_cancelled() => return GAVE_WAY,
            TurnReply::Text(text) => text,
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
        for job in &errand.jobs {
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

    /// What a turn is told of a message of `p`'s chat that the side turn `key` took.
    pub(super) fn handed_back(&self, p: &InboundParams, key: &str) -> String {
        let side = session(&conv_key(&p.transport, &p.conversation_id));
        let unstarted = self.inner.store.unstarted(key).unwrap_or(false);
        let did = match self.inner.runner.did_beside(&side, key) {
            _ if unstarted => "It was stopped before it started, so it did nothing.".to_string(),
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
        let side = &errand.key;
        for job in &errand.jobs[..errand.taken] {
            self.give_again(job, side);
        }
        // What may have arrived isn't tried again as if nothing had: that could say it twice.
        let went = || self.side_words(side).is_some() || self.reached(p, errand.since_ms).is_some();
        let wait_ms = match ended {
            "said" | "said nothing" | "overtaken" => NEWS_AFTER_MS,
            _ if went() => NEWS_AFTER_MS,
            _ => 0,
        };
        let gave_way = ended == GAVE_WAY;
        let had: Vec<_> = (errand.jobs.iter())
            .flat_map(|job| [job.key.clone(), back_key(&job.key)])
            .collect();
        self.on_conv(ck, |conv| {
            conv.unheard.following = None;
            conv.unheard.preparing = None;
            // One that gave way said nothing since they wrote, so they don't wait any longer.
            for (came, _) in conv.unheard.waiting.iter_mut().filter(|_| !gave_way) {
                *came = (*came).max(now + 1);
            }
            for followed in &mut conv.unheard.followed {
                followed.since_ms = now + 1;
                if had.contains(&followed.job.key) {
                    // Only following up had doubled it.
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
        let may = if errand.again {
            "A side turn wrote to them about these messages before, or tried to. That turn has \
             them and may be doing what they ask, so start nothing: look something up if it helps, \
             and tell them how it stands, above all if something they were told comes next hasn't \
             happened. If they have since heard all there is to tell, say nothing."
        } else if errand.takes() {
            "Answer what you know or can look up, and do something small if they ask for it. Leave \
             anything long, and anything that spends, books, needs approval or writes to someone \
             else, to that turn, and tell them it comes next."
        } else {
            "That turn has read these messages and may be doing what they ask, so start nothing: \
             look something up if it helps, and tell them how it stands."
        };
        let mut brief = format!(
            "{BRIEF} Your turn in this chat has been busy for {}, and \
             last moved {} ago{}. Write one short \
             message that is true now. Your final text goes straight to them, and that turn is \
             told what you said. {may} If nothing true would help them, reply {SILENT_REPLY}.]\n",
            minutes(errand.ran_ms),
            minutes(errand.still_ms),
            match errand.again {
                true => "",
                false => ", so they have heard nothing since they wrote",
            },
        );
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
    fn a_preparing_side_only_gives_way_for_its_own_person_and_chat() {
        let job = Job {
            sense_id: "synthetic".into(),
            key: "first".into(),
            params: InboundParams {
                idempotency_key: "first".into(),
                transport: "synthetic".into(),
                conversation_id: "room".into(),
                thread_id: None,
                sender_external_id: "person".into(),
                sent_at: 0,
                content_blocks: Vec::new(),
                attachments: Vec::new(),
                transport_meta: Value::Null,
            },
            steer: None,
            waited: None,
            saved: false,
            told: false,
            files: Vec::new(),
            burst: None,
            at: Instant::now(),
            bound_approval: IngressApprovalContext::NoneOpen,
            ask: None,
            came_from: None,
            side_turn: None,
        };
        let stop = CancelToken::new();
        let mut unheard = Unheard {
            preparing: Some((job.clone(), stop.clone())),
            ..Unheard::default()
        };
        for what in ["person", "chat", "sense", "thread"] {
            let mut other = job.clone();
            match what {
                "person" => other.params.sender_external_id = "other".into(),
                "chat" => other.params.conversation_id = "elsewhere".into(),
                "thread" => other.params.thread_id = Some("other-thread".into()),
                _ => other.sense_id = "other-sense".into(),
            }
            unheard.owe(other, false, 1);
            assert!(!stop.is_cancelled(), "{what}");
        }
        unheard.owe(job, false, 2);
        assert!(stop.is_cancelled());
        assert!(!stop.begin_work());
    }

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
