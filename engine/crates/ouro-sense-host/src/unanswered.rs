//! What a person wrote that has had no word in the place they wrote it, so the agent can be told
//! which messages those are.
//!
//! A message stops counting when something the agent sent after reading it reaches its thread, or
//! the main chat if it was written there. A reply or a tapback on the message itself counts too.
//! Words somewhere else in the chat don't, and neither does what was on its way out before the
//! agent had read it.
//!
//! Many messages need no answer, and nothing here tells those apart, so none stays for long: a
//! message is named while the turn that read it runs, and through the next turn that is shown it.
//! Then it is dropped. The list is kept in memory, so a restart forgets what a finished turn left.

use super::*;
use std::collections::hash_map::Entry;

/// Where in its chat a message was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    Main,
    /// In a thread, with the `in_reply_to` that answers there.
    Thread(String),
    /// In a thread, with no message known that an answer could name.
    Unnamed,
}

/// One message that has had no word where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered {
    /// Its platform id, when its sense gives one.
    pub message_id: Option<String>,
    /// The key it was journaled under.
    pub inbound_key: String,
    pub written: Written,
    /// What it said, or that a model refused the turn on it.
    pub text: String,
    /// Whether an earlier turn read it and left it.
    pub carried: bool,
    /// Whether something was sent there that may not have arrived.
    pub unsure: bool,
}

#[derive(Clone)]
pub(super) struct Asked {
    job: Job,
    /// What was sent before this can't be a word to it.
    since_ms: u64,
    /// The keys of what was sent since then, before a turn had read it.
    unread_at: HashSet<String>,
    /// Whether an earlier try of its turn read it.
    read_before: bool,
    carried: bool,
    /// The other messages it opened a turn with in one place, by key, with their ids. A word to one
    /// is a word to all.
    with: Vec<(String, Option<String>)>,
    /// Whether the running turn has been told of it.
    shown: bool,
}

fn message_id(job: &Job) -> Option<String> {
    (job.params.transport_meta.get("message_id")).and_then(id_text)
}

/// What the place a message was written in has had since.
enum Word {
    None,
    Unsure,
    Arrived,
}

impl Asked {
    fn id(&self) -> Option<String> {
        message_id(&self.job)
    }

    /// Its id and those of the messages it opened a turn with.
    fn ids(&self) -> impl Iterator<Item = String> {
        let with = self.with.iter().filter_map(|(_, id)| id.clone());
        self.id().into_iter().chain(with)
    }

    fn told(&self, written: Written, unsure: bool) -> Unanswered {
        Unanswered {
            message_id: self.id(),
            inbound_key: self.job.key.clone(),
            written,
            text: (self.job.said()).map_or_else(|| "[attachment]".into(), |said| said.text),
            carried: self.carried,
            unsure,
        }
    }
}

/// The running turn, as far as the list needs it.
struct Reader {
    turn: String,
    /// The thread its answer is about.
    thread: Option<String>,
    /// The messages it opened with and those it took in, by key.
    has: HashSet<String>,
    /// Whether a model ran for it. Until then it has read none of them.
    ran: bool,
    /// It died and goes on at once, as the same turn.
    goes_on: bool,
    /// Which of the asked messages come from the person it answers.
    theirs: HashSet<String>,
    /// It is a second look that no message of theirs joined.
    only_looks: bool,
}

impl Reader {
    /// Whether the agent has read `asked`, in this turn or before.
    fn read(&self, asked: &Asked) -> bool {
        asked.carried || self.has.contains(&asked.job.key) && (self.ran || asked.read_before)
    }
}

/// Where in a chat a message was written: a thread, by any message in it, or the main chat.
struct Place<'a> {
    thread: Option<String>,
    transport: &'a str,
    chat: &'a str,
}

impl Host {
    /// Whether `job` is a person's message that the agent owes a word: not a control phrase, a
    /// reaction, an answer to a card, what another session handed over or group talk, and in a chat
    /// that a message sent unprompted reaches.
    pub(super) fn owes_a_word(&self, job: &Job, ck: &str) -> bool {
        self.owes_a_word_at(job, &session_of(ck, &job.params))
    }

    pub(super) fn owes_a_word_at(&self, job: &Job, session_id: &str) -> bool {
        let p = &job.params;
        let typed = (lock(&self.inner.links).get(&job.sense_id))
            .is_some_and(|link| link.capabilities.typing);
        let answers_card = matches!(job.bound_approval, IngressApprovalContext::Open(_));
        typed
            && (job.said().is_some() || !job.files.is_empty())
            && !(answers_card || job.is_handed() || owed::is_owed_replay(&job.key))
            && !(job.is_late_file() || job.is_control() || job.is_bare_reaction())
            && self.reply_to(job, session_id).is_some()
            && (!identity::is_group(&p.transport, &p.transport_meta) || self.is_for_me(p))
    }

    /// Whether a group message is meant for the agent: it mentions it, names it or answers it.
    pub(super) fn is_for_me(&self, p: &InboundParams) -> bool {
        let me = &self.inner.config.agent_id;
        let named = |text: &str| {
            text.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '\u{2019}'))
                .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
                .any(|word| word.eq_ignore_ascii_case(me))
        };
        p.transport_meta["bot_mentioned"] == true
            || p.transport_meta["reply_to"]["from_me"] == true
            || (p.content_blocks.iter())
                .any(|b| matches!(b, ContentBlock::Text { text } if named(text)))
            || reply_target(p)
                .and_then(|id| {
                    let known = |quote: &Quote| !matches!(quote.author, QuoteAuthor::Unknown);
                    (self.sense_quote(p).filter(known)).or_else(|| self.recall_quote(p, &id))
                })
                .is_some_and(|quote| matches!(quote.author, QuoteAuthor::Agent))
    }

    /// Keeps `job`, a message the agent owes a word.
    pub(super) fn note_asked(&self, ck: &str, job: Job) {
        let read_ms = self.first_read_ms(&job.key);
        let mut read_before = read_ms.is_some();
        let left = lock(&self.inner.left_read).contains(&job.key);
        let since_ms = read_ms.unwrap_or_else(|| self.now());
        let (key, p) = (job.key.clone(), job.params.clone());
        {
            let mut asked = lock(&self.inner.asked);
            let asked = asked.entry(ck.to_string()).or_default();
            let was = asked.iter().position(|was| was.job.key == key);
            let was = was.map(|at| asked.remove(at));
            // A try that ended before a model ran is journaled too, but read nothing.
            read_before =
                (was.as_ref()).map_or(read_before, |was| left || was.read_before || was.carried);
            let (since_ms, unread_at) = was.map_or_else(
                || (since_ms, HashSet::new()),
                |was| (was.since_ms, was.unread_at),
            );
            asked.push(Asked {
                job,
                since_ms,
                unread_at,
                read_before,
                carried: false,
                with: Vec::new(),
                shown: false,
            });
        }
        if read_before {
            return;
        }
        // One still being sent is dated by its last try, which can come after this message.
        let sending = self.unconfirmed(&p.transport, &p.conversation_id);
        self.forget_asked(ck, |asked| {
            if asked.job.key == key {
                asked.unread_at.extend(sending.iter().cloned());
            }
            false
        });
    }

    /// The earliest a turn can have read the message under `key`, when it comes in again after a
    /// failed try or a restart. It may have had its word then. `None` when none has read it.
    fn first_read_ms(&self, key: &str) -> Option<u64> {
        let left = lock(&self.inner.left_read).contains(key);
        let sql = "SELECT json_array(attempts, last_started_ms) FROM turn_attempts
                   WHERE inbound_key = ?1";
        let tried = self.recall_payload(sql, &[key]).unwrap_or_default();
        match (tried[0].as_u64(), tried[1].as_u64()) {
            _ if left => Some(self.came_ms(key)),
            (Some(1), Some(started_ms)) => Some(started_ms),
            (Some(1..), _) => Some(self.came_ms(key)),
            _ => {
                let joined = self.inner.store.joined_turn(key);
                (!matches!(joined, Ok(None))).then(|| self.came_ms(key))
            }
        }
    }

    /// The keys of what was sent to a chat and has no receipt.
    fn unconfirmed(&self, transport: &str, chat: &str) -> Vec<String> {
        let sql = "SELECT json_group_array(j.idempotency_key) FROM side_effect_journal j
                   JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                   WHERE j.action = ?1 AND j.receipt IS NULL
                   AND json_extract(p.payload, '$.transport') = ?2
                   AND json_extract(p.payload, '$.conversation_id') = ?3";
        self.recall_payload(sql, &[method::OUTBOUND, transport, chat])
            .and_then(|keys| serde_json::from_value(keys).ok())
            .unwrap_or_default()
    }

    /// `sent` is about to go out. It is no word to a message no turn has read, unless it replies to
    /// that very one. Called again once it is journaled, with the messages `seen` the first time:
    /// one that came in between, even if read by now, was read after this was written.
    pub(super) fn note_sending(
        &self,
        sent: &OutboundParams,
        seen: Option<&HashSet<String>>,
    ) -> HashSet<String> {
        let ck = conv_key(&sent.transport, &sent.conversation_id);
        let turn = self.reader(&ck);
        let keys = (lock(&self.inner.asked).get(&ck).into_iter().flatten())
            .map(|asked| asked.job.key.clone())
            .collect();
        let read = |asked: &Asked| {
            seen.is_none_or(|seen| seen.contains(&asked.job.key))
                && (asked.carried || turn.as_ref().is_some_and(|turn| turn.read(asked)))
        };
        self.forget_asked(&ck, |asked| {
            let to_it =
                (sent.in_reply_to.as_ref()).is_some_and(|to| asked.ids().any(|id| id == *to));
            if !(read(asked) || to_it) {
                asked.unread_at.insert(sent.idempotency_key.clone());
            }
            false
        });
        keys
    }

    /// When the message under `key` first came in.
    fn came_ms(&self, key: &str) -> u64 {
        let sql =
            "SELECT json_array(received_at_ms) FROM inbound_journal WHERE idempotency_key = ?1";
        let at = self.recall_payload(sql, &[key]);
        at.and_then(|at| at[0].as_u64())
            .unwrap_or_else(|| self.now())
    }

    /// A turn opens with `jobs`. Those written as one thought share a word, also with one that
    /// isn't listed: in a group, only what is for the agent is. A turn can also open with messages
    /// that came minutes apart, after a restart, or that were written hours apart and came late
    /// together.
    pub(super) fn opened_with<'a>(&self, ck: &str, jobs: impl Iterator<Item = &'a Job>) {
        let mut jobs: Vec<_> = jobs.map(|job| (self.came_ms(&job.key), job)).collect();
        jobs.sort_by_key(|(came, _)| *came);
        let settle = self.inner.config.settle_ms;
        let one_thought = |(a_came, a): &(u64, &Job), (b_came, b): &(u64, &Job)| {
            let (a_sent, b_sent) = (a.params.sent_at, b.params.sent_at);
            let timed = a_sent > 0 && b_sent > 0;
            b_came - a_came <= settle && !(timed && a_sent.abs_diff(b_sent) > settle)
        };
        for thought in jobs.chunk_by(one_thought) {
            self.forget_asked(ck, |asked| {
                let own = |job: &Job| job.key == asked.job.key;
                if thought.iter().any(|(_, job)| own(job)) {
                    let place = reply_target(&asked.job.params);
                    let others = (thought.iter().map(|(_, job)| *job))
                        .filter(|job| !own(job) && reply_target(&job.params) == place);
                    asked.with = others
                        .map(|job| (job.key.clone(), message_id(job)))
                        .collect();
                }
                false
            });
        }
    }

    fn reader(&self, ck: &str) -> Option<Reader> {
        self.on_conv(ck, |conv| {
            let theirs = (lock(&self.inner.asked).get(ck).into_iter().flatten())
                .filter(|asked| conv.turn.same_voice(&asked.job, ck))
                .map(|asked| asked.job.key.clone())
                .collect();
            let opening = conv.turn.opening.clone();
            let has = std::iter::once(&opening)
                .chain(conv.turn.read().map(|job| &*job))
                .map(|job| job.key.clone())
                .collect();
            Reader {
                turn: conv.turn.key.clone(),
                thread: conv.turn.answers(),
                has,
                ran: conv.turn.ran,
                goes_on: conv.turn.goes_on,
                theirs,
                only_looks: conv.turn.only_looks(),
            }
        })
    }

    /// What the person the running turn answers has had no word on where they wrote it, oldest
    /// first: of what the turn has read, and what a turn before it left. The turn is taken to be
    /// told of each.
    pub fn unanswered(&self, transport: &str, conversation_id: &str) -> Vec<Unanswered> {
        let ck = conv_key(transport, conversation_id);
        let Some(turn) = self.reader(&ck) else {
            return Vec::new();
        };
        let named = |asked: &Asked| turn.theirs.contains(&asked.job.key) && turn.read(asked);
        let waiting: Vec<_> = (lock(&self.inner.asked).get(&ck).into_iter().flatten())
            .filter(|asked| named(asked))
            .cloned()
            .collect();
        let (mut heard, mut left) = (HashSet::new(), Vec::new());
        for asked in waiting {
            let unsure = match self.word_there(&asked) {
                Word::Arrived => {
                    heard.insert(asked.job.key);
                    continue;
                }
                word => matches!(word, Word::Unsure),
            };
            let mut told = asked.told(self.where_written(&asked.job, &ck), unsure);
            // Its words would have this turn refused too. With no answer from the records, any may be.
            if self
                .inner
                .store
                .words_refused(&told.inbound_key)
                .unwrap_or(true)
            {
                told.text = WORDS_LEFT_OUT.into();
            }
            left.push(told);
        }
        self.forget_asked(&ck, |asked| {
            let key = &asked.job.key;
            asked.shown |= left.iter().any(|told| told.inbound_key == *key);
            heard.contains(key)
        });
        left
    }

    /// Where `job` was written. A thread's `in_reply_to` is the one a turn on `job` would answer
    /// with.
    fn where_written(&self, job: &Job, ck: &str) -> Written {
        let p = &job.params;
        let to = self.reply_to(job, &session_of(ck, p));
        match to.and_then(|to| to.in_reply_to) {
            Some(id) => Written::Thread(id),
            None if reply_target(p).is_some() => Written::Unnamed,
            None => Written::Main,
        }
    }

    fn word_there(&self, asked: &Asked) -> Word {
        let p = &asked.job.params;
        let place = |thread| Place {
            thread,
            transport: &p.transport,
            chat: &p.conversation_id,
        };
        let mut arrived = self.sent_to(&place(reply_target(p)), asked);
        for id in asked.ids() {
            // A reply to a message in the main chat starts a thread under it.
            arrived.extend(self.sent_to(&place(Some(id)), asked));
        }
        match arrived.iter().max() {
            None => Word::None,
            Some(false) => Word::Unsure,
            Some(true) => Word::Arrived,
        }
    }

    /// Whether a reply to message `to` lands where message `id` was written, or under it.
    pub fn answers_there(&self, transport: &str, chat: &str, id: &str, to: &str) -> bool {
        let root = self
            .recall_inbound(&[transport, chat, id])
            .and_then(|p| reply_target(&p));
        let root = root.unwrap_or_else(|| id.to_string());
        self.in_thread(transport, chat, &root, to) || self.in_thread(transport, chat, id, to)
    }

    /// A tapback reached message `id`.
    pub(super) fn tapped(&self, transport: &str, chat: &str, id: &str) {
        let full = (transport == "imessage")
            .then(|| self.full_imessage_id(chat, id))
            .flatten();
        self.forget_asked(&conv_key(transport, chat), |asked| {
            asked.ids().any(|on| on == id || Some(&on) == full.as_ref())
        });
    }

    /// Another copy has the messages under `keys`, or may answer them before they come in again.
    pub(super) fn not_asked_here(&self, ck: &str, keys: &[String]) {
        self.forget_asked(ck, |asked| keys.contains(&asked.job.key));
    }

    /// Another copy answered what the turn `key` answers. That was a word to the messages written
    /// with it too.
    pub(super) fn heard_elsewhere(&self, key: &str) {
        let key = ouro_arc::answers(key);
        lock(&self.inner.asked).retain(|_, chat| {
            chat.retain(|asked| {
                asked.job.key != key && !asked.with.iter().any(|(with, _)| with == key)
            });
            !chat.is_empty()
        });
    }

    /// The chat's turn is over. What it read and left goes to that person's next turn there, and
    /// so does what an earlier turn left, unless this one was told of it and `settled`. A second
    /// look alone isn't their next turn, and one that died and goes on isn't over. Its answer is a word to what was written where it opened, or in
    /// the main chat when it opened with messages from more than one place.
    pub(super) fn carry_over(&self, ck: &str, settled: bool) {
        let Some(turn) = self.reader(ck) else {
            return;
        };
        if turn.goes_on {
            self.forget_asked(ck, |asked| {
                asked.read_before |= turn.read(asked);
                false
            });
            return;
        }
        let answer = self.inner.store.get_side_effect(&answer_key(&turn.turn, 1));
        let answered = (answer.ok().flatten())
            .and_then(|sent| sent.receipt)
            .is_some_and(|receipt| {
                receipt["delivered_at"].as_u64() != Some(ouro_sense_sdk::DELIVERY_UNCONFIRMED)
            });
        self.forget_asked(ck, |asked| {
            let shown = std::mem::take(&mut asked.shown);
            if !turn.has.contains(&asked.job.key) {
                return settled && asked.carried && shown && !turn.only_looks;
            }
            asked.carried = turn.read(asked);
            // One that settles without a model, such as a stranger's, is owed nothing.
            (settled && !turn.ran) || (answered && reply_target(&asked.job.params) == turn.thread)
        });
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

    /// Whether message `id` is in the thread under `root`.
    fn in_thread(&self, transport: &str, chat: &str, root: &str, id: &str) -> bool {
        let mut id = id.to_string();
        let mut seen = HashSet::new();
        // A reply can point at our own earlier reply, which has no inbound echo.
        while seen.insert(id.clone()) {
            if id == root {
                return true;
            }
            let bind = [transport, chat, &id];
            if let Some(p) = self.recall_inbound(&bind) {
                return reply_target(&p).as_deref() == Some(root);
            }
            if let Some(sent) = self.recall_outbound(&bind) {
                let Some(parent) = sent.in_reply_to else {
                    return false;
                };
                id = parent;
            } else if transport == "imessage"
                && let Some(full) = self.full_imessage_id(chat, &id)
            {
                id = full;
            } else {
                return false;
            }
        }
        false
    }

    /// What was sent to this place since `asked` was read: whether each arrived, or only may have.
    /// The empty message that closes a failed try's stream says nothing.
    fn sent_to(&self, place: &Place<'_>, asked: &Asked) -> Vec<bool> {
        let sql = "SELECT json_group_array(json_object('arrived', j.receipt IS NOT NULL
                   AND coalesce(json_extract(j.receipt, '$.delivered_at'), 1) <> CAST(?5 AS INTEGER), 'key', j.idempotency_key, 'target', json_extract(p.payload, '$.in_reply_to'), 'topic', json_extract(p.payload, '$.thread_id'))) FROM side_effect_journal j
                   JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key
                   WHERE j.action = ?1 AND j.attempted_at_ms >= CAST(?2 AS INTEGER)
                   AND (j.receipt IS NOT NULL OR j.status = 'unknown')
                   AND (trim(json_extract(p.payload, '$.text')) <> ''
                        OR json_array_length(p.payload, '$.attachments') > 0
                        OR json_extract(p.payload, '$.composed_ui') IS NOT NULL)
                   AND json_extract(p.payload, '$.transport') = ?3
                   AND json_extract(p.payload, '$.conversation_id') = ?4";
        let since = asked.since_ms.to_string();
        let unconfirmed = ouro_sense_sdk::DELIVERY_UNCONFIRMED.to_string();
        let bind = [
            method::OUTBOUND,
            &since,
            place.transport,
            place.chat,
            &unconfirmed,
        ];
        let sent = self.recall_payload(sql, &bind);
        let sent = sent.as_ref().and_then(Value::as_array);
        let reaches = |word: &&Value| {
            if !unified_threads(place.transport)
                && word["topic"].as_str() != asked.job.params.thread_id.as_deref()
            {
                return false;
            }
            match (place.thread.as_deref(), word["target"].as_str()) {
                (None, None) => true,
                (Some(root), Some(id)) => self.in_thread(place.transport, place.chat, root, id),
                _ => false,
            }
        };
        let read = |word: &&Value| {
            let key = word["key"].as_str();
            !key.is_some_and(|key| asked.unread_at.contains(key))
        };
        (sent.into_iter().flatten())
            .filter(read)
            .filter(reaches)
            .map(|word| word["arrived"] == 1)
            .collect()
    }

    fn forget_asked(&self, ck: &str, done: impl Fn(&mut Asked) -> bool) {
        let mut chats = lock(&self.inner.asked);
        if let Entry::Occupied(mut chat) = chats.entry(ck.to_string()) {
            chat.get_mut().retain_mut(|asked| !done(asked));
            if chat.get().is_empty() {
                chat.remove();
            }
        }
    }
}
