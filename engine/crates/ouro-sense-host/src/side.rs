//! What a side turn left behind. Older versions ran one beside a chat's busy turn, in the session
//! `<chat>#side`, for whoever had heard nothing for 30 seconds. The busy turn had the same message,
//! so a person could get two answers seconds apart (ouroboros#5463). None starts any more: a message
//! joins the running turn, or gets the next one.
//!
//! One that ran when its daemon stopped for an update has left rows in the journal. A message it
//! had taken is there a second time, as one of its own ([`BACK`]), and the turn that reads that one
//! is told what the side turn wrote and did.
//!
//! Also here: who in a chat has heard nothing yet ([`Unheard`]), which [`Host::relay`] asks before it
//! gives a turn another session's words, and how a running turn hears what another session sent its
//! chat ([`Host::pass_on`]).

use super::*;
use ouro_arc::SIDE_TURN_PREFIX as SIDE;
use ouro_core::waiting::BESIDE;

/// How the note on a message a side turn hands back starts and ends.
pub const HANDED_BACK: [&str; 2] = [
    "[Your side turn took this one while you were busy.",
    "with nothing else to say, reply NO_REPLY.]",
];

/// How long a person may hear nothing, or a turn stand still, before another session's words go
/// straight to the chat.
// 30 s: this lane 12-27, ouroboros#3756's minute less the 16 s a slow reply took there and 2 s to start; measured
pub(super) const ANSWER_AFTER: Duration = Duration::from_secs(30);

/// How what a side turn is asked starts.
pub const BRIEF: &str = "[You are answering beside yourself.";

/// Starts the journal key of a message a side turn took, followed by the message's own.
const BACK: &str = "back:";

/// The journal key a message comes in again under once the side turn that took it ends.
pub(super) fn back_key(key: &str) -> String {
    format!("{BACK}{key}")
}

/// The journal key of the message as it first came in.
pub(super) fn question(key: &str) -> &str {
    key.trim_start_matches(BACK)
}

/// The key of the message that the side turn sending as `key` starts from.
pub(super) fn answered_beside(key: &str) -> Option<&str> {
    let first = key.strip_prefix(SIDE)?;
    let digits = |at: &str| !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit());
    let again = first.rsplit_once('@').filter(|(_, at)| digits(at));
    Some(again.map_or(first, |(first, _)| first))
}

/// The message whose request a turn on `key` carries on: one that answers an owed message, or takes
/// back what a side turn had, has a key of its own.
pub(super) fn asked_in(key: &str) -> &str {
    let key = ouro_arc::answers(key);
    key.strip_prefix(BACK).unwrap_or(key)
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

/// The messages nothing has reached the chat since, with when each came, oldest first.
#[derive(Default)]
pub(super) struct Unheard(Vec<(u64, Job)>);

impl Unheard {
    pub(super) fn extend(&mut self, owed: Option<Job>, now: u64) {
        self.0.extend(owed.map(|job| (now, job)));
    }

    /// Keeps the messages that are `still` waiting for a turn.
    pub(super) fn retain(&mut self, still: impl Fn(&Job) -> bool) {
        self.0.retain(|(_, job)| still(job));
    }

    /// When the message `key` came, once its sender has waited [`ANSWER_AFTER`].
    pub(super) fn waiting_since(&self, key: &str, now: u64) -> Option<u64> {
        let (came, _) = self.0.iter().find(|(_, job)| job.key == key)?;
        (now.saturating_sub(*came) >= ANSWER_AFTER.as_millis() as u64).then_some(*came)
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
        let mut convs = lock(&self.inner.convs);
        let Conversations {
            running, waiting, ..
        } = &mut *convs;
        // A line sent here may be the one a waiting chat has queued.
        (running.get_mut(ck).or_else(|| waiting.get_mut(ck))).map(f)
    }

    /// Whether `job` is a person's message that the agent owes a word: not a control phrase, a
    /// reaction, an answer to a card, what another session handed over or group talk, and in a
    /// chat that a message sent unprompted reaches.
    pub(super) fn owes_a_word(&self, job: &Job, ck: &str) -> bool {
        let p = &job.params;
        let typed = (lock(&self.inner.links).get(&job.sense_id))
            .is_some_and(|link| link.capabilities.typing);
        let answers_card = matches!(job.bound_approval, IngressApprovalContext::Open(_));
        typed
            && (job.said().is_some() || !job.files.is_empty())
            && !(answers_card || job.is_handed() || owed::is_owed_replay(&job.key))
            && !(job.is_late_file() || job.is_control() || job.is_bare_reaction())
            && self.reply_to(job, ck).is_some()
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

    /// The chat of `job` shows something its turn wrote.
    pub(super) fn heard(&self, job: &Job) {
        let p = &job.params;
        self.on_conv(&conv_key(&p.transport, &p.conversation_id), |conv| {
            let elsewhere = |waits: &Job| waits.params.thread_id != p.thread_id;
            conv.unheard.retain(elsewhere);
        });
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

    /// The side turns that answered `message`, by key: those noted as doing so, and those that only
    /// their keys tell of, since releases before v2-2.0.48 noted none (ouroboros#4048). A side turn
    /// is named after the first message it took, and what comes in again names the turn that took it.
    fn sides_of(&self, message: &str) -> Vec<String> {
        let store = &self.inner.store;
        let back = back_key(message);
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let took = (self.recall_payload(sql, &[&back]))
            .and_then(|row| row["side_turn"].as_str().map(str::to_string));
        let mut sides = vec![format!("{SIDE}{message}"), format!("{SIDE}{back}")];
        if let Some(first) = took.as_deref().and_then(|side| side.strip_prefix(SIDE)) {
            let first = match first.rsplit_once('@') {
                Some((first, at)) if at.bytes().all(|b| b.is_ascii_digit()) => first,
                _ => first,
            };
            let first = first.strip_prefix(BACK).unwrap_or(first);
            sides.extend([
                format!("{SIDE}{first}"),
                format!("{SIDE}{}", back_key(first)),
            ]);
        }
        let later: Vec<_> = (sides.iter())
            .flat_map(|side| store.side_follow_ups(side).unwrap_or_default())
            .collect();
        sides.extend(later);
        for key in [message, &back] {
            sides.extend(store.answered_beside(key).unwrap_or_default());
        }
        sides.sort();
        sides.dedup();
        sides
    }

    /// What the side turn `key` sent the chat, and whether it is known to have arrived: a service
    /// can take a message without saying it delivered it. `None` when nothing went out.
    fn side_words(&self, key: &str) -> Option<(bool, String)> {
        let (sent, stored) = self.inner.store.get_side_effect_and_payload(key).ok()?;
        let sent = sent.filter(|sent| sent.status != SideEffectStatus::Cleared)?;
        let text = stored?.payload["text"].as_str()?.to_string();
        let arrived = sent.receipt.is_some_and(|receipt| {
            receipt["delivered_at"].as_u64() != Some(ouro_sense_sdk::DELIVERY_UNCONFIRMED)
        });
        Some((arrived, text))
    }

    /// What the side turn `key` wrote to the chat, for a turn that may otherwise say it again, and
    /// whether it is known to have arrived.
    fn side_wrote(&self, key: &str) -> Option<(bool, String)> {
        let (arrived, text) = self.side_words(key)?;
        let text = clip(&text, RECOVERY_SEND_CHARS);
        let wrote = match arrived {
            true => format!("It told them \"{text}\"."),
            false => format!(
                "It wrote \"{text}\", which may have arrived: look in the chat first, and say it \
                 again only if you know it didn't."
            ),
        };
        Some((arrived, wrote))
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
        let message = (m.inbound_key.strip_prefix(BACK)).unwrap_or(&m.inbound_key);
        (self.sides_of(message).into_iter())
            .filter_map(|side| match self.side_words(&side) {
                Some((arrived, words)) => Some(Some((arrived, clip(&words, RECOVERY_SEND_CHARS)))),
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
        for side in self.sides_of(message) {
            // Its last words go out under its own key, and what it sent with a tool doesn't.
            if let Some((it_arrived, wrote)) = self.side_wrote(&side) {
                arrived |= it_arrived;
                told.push(wrote);
            } else if (self.inner.runner.already_sent(&session(ck), &side, &to)).unwrap_or(false) {
                // Whether that one was confirmed isn't known here.
                told.push("It wrote to them with `send_message`.".into());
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
        let wrote = self.side_wrote(key).map(|(_, wrote)| format!(" {wrote}"));
        back_note(&wrote.unwrap_or_default(), &did)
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
