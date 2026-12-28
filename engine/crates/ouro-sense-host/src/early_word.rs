//! In a one-to-one chat, a person whose answer isn't coming within seconds hears one short line
//! about what they asked, in the agent's own words.
//!
//! The line belongs to the message, not to a turn: the turn that has the message may be deep in
//! its first model call, and a side turn ([`super::side`]) only speaks once it is done. So
//! [`WORD_AFTER_MS`] after an unanswered message the runner writes the line in one short model
//! call of its own ([`TurnRunner::early_word`](crate::runner::TurnRunner::early_word)), while the
//! turn goes on. It is dropped if anything reached the chat or the answer is being written by
//! then, and nothing stands in for a line that couldn't be written.
//!
//! A side turn that takes the message meanwhile may be as slow, so the line goes on beside it.
//! There is one until something else reaches the chat. The running turn is told of it without
//! being interrupted, and words of its own that it couldn't have written knowing that are handed
//! back ([`ouro_core::waiting::SAID_EARLY`]).

use super::*;
use ouro_arc::EARLY_WORD;
use ouro_core::waiting::{SAID_EARLY, is_a_line};

/// How long after a message nothing may have come of it.
// 8 s: this lane 12-28, ouroboros#4434's "a few seconds", past most one-step replies; guess, not measured
const WORD_AFTER_MS: u64 = 8_000;

/// How long after the first of several messages the line may wait for the last.
// 20 s: this lane 12-28, leaves the call time to end before the side turn at 30 s; guess, not measured
const WHILE_THEY_WRITE_MS: u64 = 20_000;

/// How long after its line a message the busy turn has read waits for a side turn.
// 2 min: this lane 12-28, ouroboros#4434, long enough to be news and not a second "looking"; guess, not measured
const NEWS_AFTER_WORD_MS: u64 = 120_000;

/// The line written for some of a chat's messages.
pub(super) struct EarlyWord {
    /// The messages it is about.
    keys: Vec<String>,
    /// When it went out.
    at: Option<u64>,
    /// Whether it is still being written.
    going: bool,
    /// Whether a side turn has its messages now, which leaves nobody waiting in [`Conv`].
    beside: Arc<AtomicBool>,
    stop: CancelToken,
}

impl EarlyWord {
    /// A side turn takes `jobs`: whether the line they are getting is still being written, which
    /// goes on.
    pub(super) fn goes_on_for(&mut self, jobs: &[Job]) -> bool {
        let theirs = jobs.iter().any(|job| self.keys.contains(&job.key));
        self.beside.fetch_or(self.going && theirs, Ordering::SeqCst);
        self.going && theirs
    }
}

/// A chat with no turn left has nobody to write it for, unless a side turn has its messages.
impl Drop for EarlyWord {
    fn drop(&mut self) {
        if !self.beside.load(Ordering::SeqCst) {
            self.stop.cancel();
        }
    }
}

fn key_for(message: &str) -> String {
    format!("{EARLY_WORD}{message}")
}

impl Conv {
    /// The messages that are due a line at `now`, with when each came.
    fn due_a_word(&mut self, now: u64) -> Vec<(u64, Job)> {
        let out = (self.turn.mailbox.as_ref()).is_some_and(|mailbox| mailbox.token.waits());
        let waiting = &self.unheard.waiting;
        if let Some(word) = self.unheard.word.as_ref().filter(|word| word.going) {
            let theirs = |(_, job): &(u64, Job)| word.keys.contains(&job.key);
            if self.unheard.writing
                || !(word.beside.load(Ordering::SeqCst) || waiting.iter().any(theirs))
            {
                word.stop.cancel();
            }
            return Vec::new();
        }
        let word = self.unheard.word.as_ref();
        let had = |job: &Job| word.is_some_and(|word| word.keys.contains(&job.key));
        let mut new = waiting.iter().filter(|(_, job)| !had(job));
        let Some((first, asked)) = new.next() else {
            return Vec::new();
        };
        let last = new.next_back().map_or(first, |(last, _)| last);
        let p = &asked.params;
        let due = (last + WORD_AFTER_MS).min(first + WHILE_THEY_WRITE_MS);
        if out
            || self.unheard.writing
            || now < due
            || identity::is_group(&p.transport, &p.transport_meta)
        {
            return Vec::new();
        }
        waiting.clone()
    }

    /// When the line the chat last had went out.
    fn word_at(&self) -> Option<u64> {
        self.unheard.word.as_ref()?.at
    }

    /// Until when the line holds a side turn back: not at all while the busy turn has a message
    /// to read, and otherwise until there may be news. One that only follows up keeps its own time.
    pub(super) fn word_holds_until(&mut self) -> u64 {
        let Some((word, at)) = (self.unheard.word.as_ref()).and_then(|w| Some((w, w.at?))) else {
            return 0;
        };
        let waiting = &self.unheard.waiting;
        let had = waiting.iter().all(|(_, job)| word.keys.contains(&job.key));
        let waits = |job: &Job| waiting.iter().any(|(_, theirs)| theirs.key == job.key);
        let queued = self.queue.iter().any(waits);
        let mailbox = self.turn.mailbox.as_mut();
        let unread = mailbox.is_some_and(|mailbox| mailbox.unread().0.any(|job| waits(job)));
        match had && !waiting.is_empty() && !queued && !unread {
            true => at + NEWS_AFTER_WORD_MS,
            false => 0,
        }
    }

    /// Hands the running turn `words` to read with its next step, which interrupt nothing.
    fn tell_quietly(&mut self, words: &str, id: Option<&str>, early_at: Option<u64>) -> bool {
        let Some(mailbox) = self.turn.open_mailbox() else {
            return false;
        };
        let added = match early_at {
            Some(at) => mailbox.token.early_word(words, id, at),
            None => mailbox.token.note(words),
        };
        if added {
            mailbox.steers.push(None);
        }
        true
    }
}

impl Host {
    /// Starts the line for whoever is due one in the chat `ck`.
    pub(super) fn look_for_a_word(&self, ck: &str) {
        let now = self.now();
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        let due = self.on_conv(ck, |conv| (conv.due_a_word(now), conv.word_at()));
        let Some((due, last_word)) = due else {
            return;
        };
        let Some((came, first)) = due.first().cloned() else {
            return;
        };
        // Looked for before what arrived, or its receipt could come between the two.
        let sending = self.is_sending(&first.params, came);
        // Whoever wrote since is looked at next time.
        if let Some(at) = self.reached(&first.params, came) {
            self.on_conv(ck, |conv| conv.unheard.heard(at));
            return;
        }
        if last_word.is_some_and(|at| self.reached(&first.params, at).is_none()) {
            return;
        }
        let keys: Vec<String> = due.iter().map(|(_, job)| job.key.clone()).collect();
        // A daemon that restarted has it in the journal alone.
        let before = keys
            .iter()
            .any(|key| self.side_words(&key_for(key)).is_some());
        // An answer on its way needs no line. One that fails is looked at next time.
        if sending && !before {
            return;
        }
        let (stop, beside) = (CancelToken::new(), Arc::<AtomicBool>::default());
        let word = EarlyWord {
            keys,
            at: before.then_some(came),
            going: !before,
            beside: Arc::clone(&beside),
            stop: stop.clone(),
        };
        let slot = format!("{ck}#word");
        if !before && !lock(&self.inner.active_keys).insert(slot.clone()) {
            return;
        }
        self.on_conv(ck, |conv| conv.unheard.word = Some(word));
        if before {
            return;
        }
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let (host, ck) = (self.clone(), ck.to_string());
        std::thread::spawn(move || {
            let jobs: Vec<Job> = due.into_iter().map(|(_, job)| job).collect();
            let wrote =
                ouro_core::panics::catch(|| host.write_early(&ck, &jobs, came, &stop, &beside));
            let ended = wrote.unwrap_or("panicked");
            let now = host.now();
            host.on_conv(&ck, |conv| {
                if let Some(word) = &mut conv.unheard.word {
                    word.going = false;
                    word.at = (ended == "said").then_some(now);
                }
            });
            host.emit(
                "early_word",
                Level::Info,
                &[
                    ("sense_id", json!(first.sense_id)),
                    ("conversation_id", json!(first.params.conversation_id)),
                    ("ended", json!(ended)),
                    ("waited_ms", json!(now.saturating_sub(came))),
                ],
            );
            host.release(&slot);
        });
    }

    /// Whether something but an early word, tried since `since_ms`, is on its way to that chat.
    fn is_sending(&self, p: &InboundParams, since_ms: u64) -> bool {
        let sending = self.inner.store.is_sending(&p.conversation_id, since_ms);
        sending.unwrap_or(false)
    }

    /// Writes the line for `jobs`, the first of which came at `came`, and sends it if they still
    /// wait. Returns how that went.
    fn write_early(
        &self,
        ck: &str,
        jobs: &[Job],
        came: u64,
        stop: &CancelToken,
        beside: &AtomicBool,
    ) -> &'static str {
        let (Some(first), Some(last)) = (jobs.first(), jobs.last()) else {
            return "nobody waits";
        };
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
        let said = jobs.iter().map(|job| match job.said() {
            Some(said) => said.text,
            None => "[a file, with no words]".into(),
        });
        let (key, session) = (key_for(&first.key), session_of(ck, p));
        let to = self.reply_to(last, &session);
        let request = TurnRequest {
            session_id: session,
            text: said.collect::<Vec<_>>().join("\n"),
            sender,
            attempt: 1,
            cancel: stop.clone(),
            media: Vec::new(),
            group: None,
            reply_to: to.clone(),
            clean_context: true,
            inbound_key: Some(key.clone()),
        };
        let text = self.inner.runner.early_word(&request);
        let Some(text) = text.filter(|text| !ouro_core::is_silent_reply(text)) else {
            return "said nothing";
        };
        if !is_a_line(&text) {
            return "too long";
        }
        let still = self.on_conv(ck, |conv| {
            let unheard = &conv.unheard;
            let waits = |(_, job): &(u64, Job)| job.key == first.key;
            !unheard.writing && (beside.load(Ordering::SeqCst) || unheard.waiting.iter().any(waits))
        });
        let still = still.unwrap_or(beside.load(Ordering::SeqCst));
        // One on its way would land above the line. Looked for first, or its receipt could come
        // between the two.
        let sending = self.is_sending(p, came);
        if stop.is_cancelled() || !still || sending || self.reached(p, came).is_some() {
            return "overtaken";
        }
        let handed = Handed {
            from: &side::session(ck),
            text: text.trim(),
            in_reply_to: to.as_ref().and_then(|to| to.in_reply_to.as_deref()),
            key: &key,
        };
        let runner = &self.inner.runner;
        let sent = runner.send_handed(self, &first.sense_id, &p.conversation_id, &handed);
        // What may have arrived counts too: a second line would say it twice.
        match sent.is_ok() || self.side_words(&key).is_some() {
            true => "said",
            false => "not delivered",
        }
    }

    /// Tells the turn running in a chat of the early word that went there while it worked. False
    /// when no turn runs there.
    pub fn early_word_went(
        &self,
        transport: &str,
        conversation_id: &str,
        words: &str,
        id: Option<&str>,
    ) -> bool {
        let now = self.now();
        let told = self.on_conv(&conv_key(transport, conversation_id), |conv| {
            conv.tell_quietly(words, id, Some(now))
        });
        told.unwrap_or(false)
    }

    /// The early words sent for `jobs`, quoted for a side turn that would otherwise say one again,
    /// and whether all are known to have arrived. `None` when there are none.
    pub(super) fn early_words_to(&self, jobs: &[Job]) -> Option<(bool, String)> {
        let sent = |job: &Job| self.side_words(&key_for(side::first_key(&job.key)));
        let words: Vec<_> = jobs.iter().filter_map(sent).collect();
        let quoted =
            |(_, word): &(bool, String)| format!("\"{}\"", clip(word, RECOVERY_SEND_CHARS));
        let line = words.iter().map(quoted).collect::<Vec<_>>().join(" and ");
        (!words.is_empty()).then(|| (words.iter().all(|(arrived, _)| *arrived), line))
    }

    /// Whether `text`, from the turn answering `p`, may say the early word again: it is short, and
    /// that turn hasn't read of the word yet.
    pub(super) fn may_repeat_word(&self, p: &InboundParams, text: &str) -> bool {
        let unaware = self.on_conv(&conv_key(&p.transport, &p.conversation_id), |conv| {
            let mailbox = conv.turn.mailbox.as_ref();
            mailbox.is_some_and(|mailbox| mailbox.token.early_word_at().is_some())
        });
        is_a_line(text) && unaware.unwrap_or(false)
    }

    /// Tells the turn that `text`, which it wrote on the way to more work, wasn't sent.
    pub(super) fn hand_back(&self, p: &InboundParams, text: &str) {
        let text = clip(text, RECOVERY_SEND_CHARS);
        let note = format!("[Not sent: \"{text}\". {SAID_EARLY}]");
        self.on_conv(&conv_key(&p.transport, &p.conversation_id), |conv| {
            conv.tell_quietly(&note, None, None)
        });
    }
}
