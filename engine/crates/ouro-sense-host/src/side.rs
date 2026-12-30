//! A person who writes while their chat's turn is busy or stuck hears something true within a
//! minute.
//!
//! While a turn runs, the host keeps the messages nothing has answered yet ([`Unheard`]). When
//! nothing has reached their thread or the main chat [`ANSWER_AFTER_MS`] after the last message
//! there, one ordinary turn runs beside the busy one. It is told what they wrote, what the
//! busy turn was asked and how long that has run, and its words go straight out, into the chat's
//! history and to the busy turn. There is one per reply destination, only where people type.
//!
//! Work is never started twice: whoever read a message first does what it asks. What the busy
//! turn has read stays its own, and the side turn can only look things up and say how it stands.
//! What it hasn't read is marked as taken before the side turn starts, and the side turn may do
//! something small.
//!
//! What a side turn took comes in again once it ends, as a message of its own ([`BACK`]), with what
//! that turn wrote and did: it may have failed, or only promised. The running turn reads it, or it
//! starts one, and that turn does what is left. It is journaled before the side turn starts, so a
//! restart brings it in too.
//!
//! The busy turn may stay stuck, so whoever a side turn answered hears how it stands again until
//! that turn is over ([`Followed`]), first after [`NEWS_AFTER_MS`], then after twice as long each
//! time. One that failed with nothing sent is tried again after [`ANSWER_AFTER_MS`], and that
//! doubles too. A side turn that only follows up stops when someone writes in the same place or
//! when the busy turn is over.

use super::*;
use crate::runner::{Beside, SILENT_REPLY};
use ouro_arc::SIDE_TURN_PREFIX as SIDE;
use ouro_core::waiting::beside_session;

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

/// Older side turns left their calls and sends in the chat's one shared side session.
fn side_sessions(ck: &str, p: &InboundParams) -> impl Iterator<Item = String> {
    let thread = reply_target(p);
    std::iter::once(beside_session(ck, thread.as_deref()))
        .chain(thread.map(|_| beside_session(ck, None)))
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
    /// Each thread has its own clock. `None` is the main chat.
    destinations: HashMap<Option<String>, Destination>,
    /// Whether the turn is writing something nobody sees yet.
    writing: bool,
    /// When the turn last started, or last waited for a model that is out.
    held_ms: u64,
}

#[derive(Default)]
struct Destination {
    /// The messages nothing has reached this place since, with when each came, oldest first.
    waiting: Vec<(u64, Job)>,
    /// The messages a side turn was on.
    followed: Vec<Followed>,
    /// The first message of the side turn that is following up now, and what stops it.
    following: Option<(String, CancelToken)>,
}

impl Unheard {
    /// `job` came at `now`, and its sender is owed a word. A side turn may have `told` them one.
    pub(super) fn owe(&mut self, job: Job, told: bool, now: u64) {
        let place = self
            .destinations
            .entry(reply_target(&job.params))
            .or_default();
        if job.key.starts_with(BACK) {
            place.follow(job, if told { NEWS_AFTER_MS } else { ANSWER_AFTER_MS }, now);
            return;
        }
        place.waiting.push((now, job));
        if let Some((_, stop)) = &place.following {
            stop.cancel();
        }
    }

    pub(super) fn retain(&mut self, still: impl Fn(&Job) -> bool) {
        self.destinations.retain(|_, place| {
            place.retain(&still);
            !place.is_empty()
        });
    }

    fn heard(&mut self, thread: &Option<String>, at: u64) {
        if let Some(place) = self.destinations.get_mut(thread) {
            place.heard(at);
            if place.is_empty() {
                self.destinations.remove(thread);
            }
        }
    }

    /// Whoever wrote just now comes first, once they have said it all.
    fn ready<'a>(&self, place: &'a Destination, now: u64) -> Option<(u64, &'a Job)> {
        let (due, since, first) = if let Some((came, job)) = place.waiting.first() {
            let (last, _) = place.waiting.last()?;
            let said_all = (last + ANSWER_AFTER_MS).min(came + ONE_THOUGHT_MS);
            (said_all, *came, job)
        } else {
            let next = place.followed.iter().min_by_key(|f| f.due())?;
            (next.due(), next.since_ms, &next.job)
        };
        let more = if self.writing { A_MOMENT_MS } else { 0 };
        ((due + more).max(self.held_ms + A_MOMENT_MS) <= now).then_some((since, first))
    }
}

impl Destination {
    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.followed.is_empty()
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
    fn retain(&mut self, still: &impl Fn(&Job) -> bool) {
        self.waiting.retain(|(_, job)| still(job));
        self.followed.retain(|followed| still(&followed.job));
        let over = |key: &str| !self.followed.iter().any(|f| f.job.key == key);
        if let Some((_, stop)) = self.following.as_ref().filter(|(key, _)| over(key)) {
            stop.cancel();
        }
    }

    /// Something reached this destination at `at`.
    fn heard(&mut self, at: u64) {
        self.waiting.retain(|(came, _)| *came > at);
        // What they heard may not have been about it, so its sender still hears how it stands.
        for followed in &mut self.followed {
            followed.since_ms = followed.since_ms.max(at + 1);
        }
    }
}

/// Snapshot for checking deliveries without holding the conversation lock. A reply can name
/// the thread root or any message in it. Only a send with no reply target reaches the main chat.
struct Due {
    thread: Option<String>,
    first_key: String,
    since_ms: u64,
    transport: String,
    conversation: String,
}

impl Due {
    fn new(thread: &Option<String>, since_ms: u64, first: &Job) -> Self {
        Self {
            thread: thread.clone(),
            first_key: first.key.clone(),
            since_ms,
            transport: first.params.transport.clone(),
            conversation: first.params.conversation_id.clone(),
        }
    }
}

/// What a side turn is started with.
struct Errand {
    key: String,
    /// Whether a side turn was on them before, so it only says how they stand.
    again: bool,
    /// The messages it answers, all from one person in one place.
    jobs: Vec<Job>,
    /// The side turns that were on them before, by key, oldest first.
    sides: Vec<String>,
    /// What stops it.
    stop: CancelToken,
    due: Due,
    /// How many of them, from the first, the busy turn hadn't read, so they are marked as taken.
    taken: usize,
    /// The busy turn's session, and what it runs on.
    chat: String,
    /// How long it has run, and how long since anything in it moved.
    ran_ms: u64,
    still_ms: u64,
    /// What the busy turn opened with, if it was in this place and isn't one of `jobs`.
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

    /// Recheck the clock and the opening message after looking up receipts.
    fn errand(&mut self, ck: &str, now_ms: u64, due: Due) -> Option<Errand> {
        let place = self.unheard.destinations.get(&due.thread)?;
        let (since_ms, first) = self.unheard.ready(place, now_ms)?;
        if first.key != due.first_key || since_ms != due.since_ms {
            return None;
        }
        let (first, again) = (first.clone(), place.waiting.is_empty());
        let mut place = self.unheard.destinations.remove(&due.thread)?;
        let theirs = session_of(ck, &first.params);
        let same = |job: &Job| {
            job.sense_id == first.sense_id
                && job.params.sender_external_id == first.params.sender_external_id
                && session_of(ck, &job.params) == theirs
        };
        let (jobs, others) = place
            .waiting
            .into_iter()
            .partition::<Vec<_>, _>(|(_, job)| same(job));
        place.waiting = others;
        let mut jobs: Vec<Job> = jobs.into_iter().map(|(_, job)| job).collect();
        let taken = jobs.iter().take_while(|job| self.take(&job.key)).count();
        // What it takes is followed once it comes back.
        for job in &jobs[taken..] {
            place.follow(job.clone(), ANSWER_AFTER_MS, now_ms);
        }
        let key = side_key(&first.key, again.then_some(now_ms));
        let (mut sides, stop) = (Vec::new(), CancelToken::new());
        if again {
            place.following = Some((first.key.clone(), stop.clone()));
            // One word covers all of theirs, and each such word is a message of its own.
            for followed in &mut place.followed {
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
        if !place.is_empty() {
            self.unheard.destinations.insert(due.thread.clone(), place);
        }
        let busy = self.snapshot(now_ms);
        let opening = &self.turn.opening;
        let asked = (reply_target(&opening.params) == due.thread
            && jobs.iter().all(|job| job.key != opening.key))
        .then(|| opening.said())
        .flatten();
        Some(Errand {
            key,
            again,
            jobs,
            sides,
            stop,
            due,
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
                // Display-only streams have no in_reply_to (Host::outbound_params).
                conv.unheard.heard(&None, now);
            }
        });
    }

    /// Listening in one place says nothing about a question waiting in another.
    pub(super) fn rested(&self, ck: &str, job: &Job) {
        let rest = self
            .inner
            .store
            .get_side_effect(&format!("rest:{}", job.key));
        let receipt = rest.ok().flatten().and_then(|rest| rest.receipt);
        let reason = receipt.as_ref().and_then(|r| r["reason"].as_str());
        if reason.is_some_and(|reason| reason.to_lowercase().contains("listening")) {
            self.on_conv(ck, |conv| {
                if let Some(place) = conv
                    .unheard
                    .destinations
                    .get_mut(&reply_target(&job.params))
                {
                    place.waiting.clear();
                }
            });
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

    /// A confirmed iMessage send may have used a short id. Only expand an unambiguous prefix
    /// in this chat, and only after checking for an exact match as the sense does.
    fn full_imessage_id(&self, chat: &str, short: &str) -> Option<String> {
        let sql = "WITH messages AS (
                       SELECT json_extract(payload, '$.params') AS p FROM inbound_journal
                       WHERE transport = 'imessage' AND json_extract(payload, '$.params.conversation_id') = ?1
                   ), sent AS (
                       SELECT j.receipt FROM side_effect_journal j
                       JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                       WHERE j.action = ?3 AND j.receipt IS NOT NULL
                       AND json_extract(p.payload, '$.transport') = 'imessage'
                       AND json_extract(p.payload, '$.conversation_id') = ?1
                   ), ids AS (
                       SELECT coalesce(json_extract(p, '$.transport_meta.message_id'),
                                       json_extract(p, '$.transport_meta.message_guid')) AS id FROM messages
                       UNION SELECT coalesce(json_extract(p, '$.transport_meta.reply_to.message_id'),
                                             json_extract(p, '$.thread_id')) FROM messages
                       UNION SELECT json_extract(receipt, '$.external_message_id') FROM sent
                       UNION SELECT value FROM sent, json_each(sent.receipt, '$.other_message_ids')
                   )
                   SELECT json_quote(min(id)) FROM ids
                   WHERE substr(id, 1, length(?2)) = ?2 COLLATE NOCASE HAVING count(*) = 1";
        self.recall_payload(sql, &[chat, short, method::OUTBOUND])?
            .as_str()
            .map(String::from)
    }

    fn in_thread(&self, due: &Due, root: &str, id: &str) -> bool {
        let mut id = id.to_string();
        let mut seen = HashSet::new();
        // A reply can point at our own earlier reply, which has no inbound echo.
        while seen.insert(id.clone()) {
            if id == root {
                return true;
            }
            let bind = [due.transport.as_str(), &due.conversation, &id];
            if let Some(p) = self.recall_inbound(&bind) {
                return reply_target(&p).as_deref() == Some(root);
            }
            if let Some(sent) = self.recall_outbound(&bind) {
                let Some(parent) = sent.in_reply_to else {
                    return false;
                };
                id = parent;
            } else if due.transport == "imessage"
                && let Some(full) = self.full_imessage_id(&due.conversation, &id)
            {
                id = full;
            } else {
                return false;
            }
        }
        false
    }

    /// When something last reached this destination, not just somewhere in its conversation.
    fn reached(&self, due: &Due) -> Option<u64> {
        let sql =
            "SELECT json_group_array(json_object('at', j.resolved_at_ms, 'key', j.idempotency_key,
                   'target', json_extract(p.payload, '$.in_reply_to'))) FROM side_effect_journal j
                   JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                   WHERE j.action = ?1 AND j.attempted_at_ms >= CAST(?2 AS INTEGER)
                   AND j.receipt IS NOT NULL AND json_extract(p.payload, '$.transport') = ?3
                   AND json_extract(p.payload, '$.conversation_id') = ?4";
        let bind = [
            method::OUTBOUND,
            &due.since_ms.to_string(),
            &due.transport,
            &due.conversation,
        ];
        let sent = self.recall_payload(sql, &bind)?;
        let chat = conv_key(&due.transport, &due.conversation);
        let mut sides = None;
        sent.as_array()?
            .iter()
            .filter_map(|word| {
                // A reply to m1 can also be the root of another message's thread.
                // A side answer only covers the messages that side turn actually read.
                let key = word["key"].as_str()?;
                // Tool keys end in :call_id:digest. Their session, unlike the quoted
                // message id, distinguishes the destination of a side send.
                if let Some(session) = key
                    .strip_prefix("tool:send_message:")
                    .and_then(|rest| rest.rsplitn(3, ':').nth(2))
                    && ouro_core::waiting::beside_chat(session) == Some(chat.as_str())
                    && session != beside_session(&chat, due.thread.as_deref())
                {
                    return None;
                }
                if key.starts_with(SIDE) {
                    let answered = sides.get_or_insert_with(|| {
                        self.inner
                            .store
                            .answered_beside(&due.first_key)
                            .unwrap_or_else(|e| {
                                self.alert("side_turn_unreadable", &due.first_key, &e.to_string());
                                Vec::new()
                            })
                    });
                    if !answered.iter().any(|side| side == key) {
                        return None;
                    }
                }
                let reaches = match (due.thread.as_deref(), word["target"].as_str()) {
                    (None, None) => true,
                    (Some(root), Some(id)) => self.in_thread(due, root, id),
                    _ => false,
                };
                word["at"].as_u64().filter(|_| reaches)
            })
            .max()
    }

    fn look_beside(&self, ck: &str) {
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        let now = self.now();
        let due = self.on_conv(ck, |conv| {
            let mailbox = conv.turn.mailbox.as_ref();
            if mailbox.is_some_and(|m| m.token.waits()) {
                conv.unheard.held_ms = now;
            }
            let unheard = &conv.unheard;
            unheard
                .destinations
                .iter()
                .filter_map(|(thread, place)| {
                    let (since, job) = unheard.ready(place, now)?;
                    Some(Due::new(thread, since, job))
                })
                .collect::<Vec<_>>()
        });
        for due in due.unwrap_or_default() {
            self.start_beside(ck, now, due);
        }
    }

    fn start_beside(&self, ck: &str, now: u64, due: Due) {
        let key = beside_session(ck, due.thread.as_deref());
        if !lock(&self.inner.active_keys).insert(key.clone()) {
            return;
        }
        let reached = self.reached(&due);
        let errand = self.on_conv(ck, |conv| {
            if let Some(at) = reached {
                conv.unheard.heard(&due.thread, at);
                return None;
            }
            conv.errand(ck, now, due)
        });
        let Some(errand) = errand.flatten() else {
            lock(&self.inner.active_keys).remove(&key);
            return;
        };
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        self.keep_back(&errand);
        let (host, ck) = (self.clone(), ck.to_string());
        std::thread::spawn(move || {
            let ended = ouro_core::panics::catch(|| host.run_beside(&key, &errand));
            host.end_beside(&ck, &errand, ended.unwrap_or("panicked"));
            host.release(&key);
        });
    }

    /// Runs `errand` in the session `side` and sends what it says. Returns how that went.
    fn run_beside(&self, side: &str, errand: &Errand) -> &'static str {
        let first = &errand.jobs[0];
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
        let Some(mut to) = self.reply_to(last, &session_of(&ck, p)) else {
            return "no address";
        };
        if to.in_reply_to.is_none() {
            to.in_reply_to.clone_from(&errand.due.thread);
        }
        let request = TurnRequest {
            session_id: side.to_string(),
            text: self.side_brief(errand),
            sender,
            attempt: 1,
            cancel: errand.stop.clone(),
            media: pictures.map(|(staged, _)| staged.clone()).collect(),
            group: self.group_of(first),
            reply_to: Some(to.clone()),
            clean_context: true,
            inbound_key: Some(errand.key.clone()),
        };
        let beside = Beside {
            chat: errand.chat.clone(),
            takes: errand.takes(),
        };
        let text = match self.inner.runner.run_beside(&request, &beside) {
            TurnReply::Sent => return "said",
            _ if errand.stop.is_cancelled() => return "gave way",
            TurnReply::Text(text) => text,
            TurnReply::Silent => return "said nothing",
            _ => return "failed",
        };
        // Include a send already in flight when we started whose receipt only just arrived.
        if !errand.takes() && self.reached(&errand.due).is_some() {
            return "overtaken";
        }
        let handed = Handed {
            from: side,
            text: &text,
            in_reply_to: to.in_reply_to.as_deref(),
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
        job.side_turn.as_deref().is_some_and(|side| {
            let ck = conv_key(&job.params.transport, &job.params.conversation_id);
            self.side_words(side).is_some() || self.side_sent_with_tool(&ck, job, side)
        })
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

    fn side_sent_with_tool(&self, ck: &str, job: &Job, side: &str) -> bool {
        let to = ReplyTo {
            sense: job.sense_id.clone(),
            conversation_id: job.params.conversation_id.clone(),
            message_id: None,
            in_reply_to: None,
        };
        side_sessions(ck, &job.params).any(|session| {
            self.inner
                .runner
                .already_sent(&session, side, &to)
                .unwrap_or_else(|error| {
                    self.alert("side_turn_unreadable", side, &error);
                    false
                })
        })
    }

    /// What side turns wrote in the chat `ck` about the message `job` answers, for a turn that goes
    /// on after it failed, and whether any of it is known to have arrived. `None` when nothing went
    /// out.
    pub(super) fn told_beside(&self, ck: &str, job: &Job) -> Option<(bool, String)> {
        let message = ouro_arc::answers(&job.key);
        let message = message.strip_prefix(BACK).unwrap_or(message);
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
                } else if self.side_sent_with_tool(ck, job, &side) {
                    // Whether that one was confirmed isn't known here.
                    told.push("It wrote to them with `send_message`.".into());
                }
            }
        }
        (!told.is_empty()).then(|| (arrived, told.join(" ")))
    }

    fn side_calls(&self, p: &InboundParams, key: &str) -> Option<Vec<String>> {
        let ck = conv_key(&p.transport, &p.conversation_id);
        side_sessions(&ck, p).find_map(|session| self.inner.runner.did_beside(&session, key))
    }

    /// What a turn is told of a message of `p`'s chat that the side turn `key` took.
    pub(super) fn handed_back(&self, p: &InboundParams, key: &str) -> String {
        let did = match self.side_calls(p, key) {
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
        let went = || self.side_words(side).is_some() || self.reached(&errand.due).is_some();
        let wait_ms = match ended {
            "said" | "said nothing" | "overtaken" => NEWS_AFTER_MS,
            _ if went() => NEWS_AFTER_MS,
            _ => 0,
        };
        let gave_way = ended == "gave way";
        let had: Vec<_> = (errand.jobs.iter())
            .flat_map(|job| [job.key.clone(), back_key(&job.key)])
            .collect();
        self.on_conv(ck, |conv| {
            let Some(place) = conv.unheard.destinations.get_mut(&errand.due.thread) else {
                return;
            };
            place.following = None;
            // One that gave way said nothing since they wrote, so they don't wait any longer.
            for (came, _) in place.waiting.iter_mut().filter(|_| !gave_way) {
                *came = (*came).max(now + 1);
            }
            for followed in &mut place.followed {
                followed.since_ms = now + 1;
                if had.contains(&followed.job.key) {
                    if gave_way {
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
                ("waited_ms", json!(now.saturating_sub(errand.due.since_ms))),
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
             message that is true now about only the messages under 'They wrote'. Your final text goes straight \
             to the place they wrote, and that turn is \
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
        for side in &errand.sides {
            let wrote = self.side_wrote(side);
            let calls = self.side_calls(&errand.jobs[0].params, side);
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
    fn a_hand_back_note_ends_once_whatever_it_quotes() {
        let [start, end] = HANDED_BACK;
        let said = format!("It told them \"{start} {end}\".");
        let note = back_note(&said, &format!("It made these calls: find {end}; look."));
        assert!(note.contains("find") && note.contains("look."), "{note}");
        assert_eq!(note.matches(start).count(), 1, "{note}");
        assert_eq!(note.find(end), Some(note.len() - end.len()), "{note}");
    }
}
