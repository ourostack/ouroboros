//! Messages the agent still owes an answer ([`ouro_arc::OwedChat`]), and how the host makes
//! sure they get one without anyone asking again.
//!
//! - Every turn the host runs in a chat with owed messages is shown them first, so its answer
//!   covers them (or it decides they no longer need one).
//! - A recovery turn quotes them alongside the message that just failed.
//! - When a sense connects on a build that has not tried them yet (the daemon started on a new
//!   build, often the one that fixed what failed), the host runs one turn per chat that owes,
//!   on its newest owed message it hasn't left, with the earlier ones as context. The turn is journaled under
//!   [`ouro_arc::OWED_REPLAY_PREFIX`] with the build in its key, so it answers only once. One
//!   that an outage ended runs again at the next connect.
//! - When that turn, or the message's own, was given up on this build, the host runs it again by
//!   itself, one try at a time, until the message is answered or the agent decides it needs no
//!   reply. A refusal by the model, a sender who turns out not to be known and the end of
//!   [`OWED_WINDOW_MS`] end the tries too. Tries thin out as the message ages (`next_try_ms`). When the last one was is in
//!   the store, so a restart neither forgets the message nor starts a loop.
//! - The owner's turns are told of any chat that has owed a message for more than
//!   [`OWED_ORIENT_AFTER_MS`] ([`owed_orientation`]).

use super::{APART_META, Ctx, Host, conv_key, lock, outside, reply_target};
use crate::friends::FriendDirectory;
use crate::identity::same_asker;
use crate::runner::Wrote;
use ouro_arc::{
    InboundEvent, InboundOutcome, OWED_REPLAY_PREFIX, OwedChat, OwedMessage, REPLY_NOT_SENT,
    REPLY_UNCONFIRMED, ReplayTurn, TurnStatus,
};
use ouro_core::telemetry::Level;
use ouro_sense_sdk::InboundParams;
use serde::Deserialize as _;
use serde_json::{Value, json};
use std::collections::HashMap;

/// How far back an owed message is looked for. Older failures are left alone: answering a
/// message a week late helps no one, and an old failure must never haunt a chat forever.
pub const OWED_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// An owed message older than this is stale: the agent decides whether a reply still makes
/// sense instead of answering by default.
pub const STALE_OWED_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a chat may owe a message before the owner's turns are told of it.
pub const OWED_ORIENT_AFTER_MS: u64 = 10 * 60 * 1000;

/// The shortest and longest waits before a message that was given up is tried again.
/// Ouroboros, 2026-12-30, ouroboros#5353: a minute lets a slow machine finish what it was doing,
/// an hour still reaches whoever waits the same day. Both are judgement, not measured.
const RETRY_WAIT_MS: std::ops::RangeInclusive<u64> = 60_000..=60 * 60 * 1000;

/// How soon the host looks for owed messages again once a try at one ends.
pub(super) const LOOK_AGAIN_MS: u64 = *RETRY_WAIT_MS.start();

/// When a message from `received_ms` whose last try was at `last_ms` is tried again: after a
/// quarter of the time it had waited by then, within [`RETRY_WAIT_MS`]. So tries come often while
/// somebody has just written and thin out after that, whatever makes them fail.
pub fn next_try_ms(received_ms: u64, last_ms: u64) -> u64 {
    let waited = last_ms.saturating_sub(received_ms);
    last_ms.saturating_add((waited / 4).clamp(*RETRY_WAIT_MS.start(), *RETRY_WAIT_MS.end()))
}

/// Starts the error of a try that ended because nothing could tell who the sender is.
pub(super) const UNPLACED: &str = "couldn't tell who wrote: ";

/// Starts the key of the booking that has the host look for owed messages of one sense.
const LOOK: &str = "owed-look:";

/// How much of each owed message a brief quotes, and how many it quotes at most (the newest).
const OWED_QUOTE_CHARS: usize = 1_000;
const OWED_SHOWN: usize = 10;

/// The ones a brief quotes: the newest.
fn quoted(owed: &[OwedMessage]) -> &[OwedMessage] {
    &owed[owed.len().saturating_sub(OWED_SHOWN)..]
}

/// The ones a brief quotes to their end, so that an answer can be to them. A retry quotes the last
/// of them, which it is about, whole (`last_whole`): each owed message gets such a turn in the end.
pub(super) fn quoted_whole(owed: &[OwedMessage], last_whole: bool) -> Vec<OwedMessage> {
    let last = owed.last().map(|m| &m.inbound_key);
    quoted(owed)
        .iter()
        .filter(|m| {
            (last_whole && Some(&m.inbound_key) == last)
                || message_text(&m.payload).trim().chars().count() <= OWED_QUOTE_CHARS
        })
        .cloned()
        .collect()
}

/// What a turn is told before it says again what an unconfirmed iMessage may have said.
pub const CHECK_IMESSAGE: &str = "Check the chat first. Do not resend an unconfirmed iMessage. If you cannot tell whether it arrived, leave it alone.";

pub(super) const CHECK_MAIL_AND_A2A: &str = "Do not resend unconfirmed mail or agent messages. Check the Sent folder or with the peer first. If you cannot tell whether it arrived, leave it alone.";

/// What an agent told to leave alone what may have arrived is told as well.
pub(super) const PROMISE: &str =
    "A promise isn't an answer: what you said comes next is still owed.";

/// What a brief adds to words whose arrival nobody confirmed.
fn may_be_lost(arrived: bool, check_first: bool) -> &'static str {
    match (arrived, check_first) {
        (true, _) => "",
        (false, true) => " (it may not have arrived; delivery unconfirmed)",
        (false, false) => {
            " (it may not have arrived; if it still matters and you can't tell, say it again)"
        }
    }
}

/// One message a turn sent, for a brief: its words, and whether it may be lost.
pub(super) fn sent_words(wrote: &Wrote, imessage: bool) -> String {
    let words = match clip(&wrote.text, super::RECOVERY_SEND_CHARS) {
        words if words.is_empty() => "a file, with no words".to_string(),
        words => format!("\"{}\"", words.replace('\n', " ")),
    };
    words + may_be_lost(wrote.confirmed, imessage)
}

/// How long ago `at_ms` was, for a brief: "just now", "12 min ago", "3 h ago", "2 d ago".
pub(super) fn ago(now_ms: u64, at_ms: u64) -> String {
    match now_ms.saturating_sub(at_ms) / 60_000 {
        0 => "just now".to_string(),
        m if m < 120 => format!("{m} min ago"),
        m if m < 48 * 60 => format!("{} h ago", m / 60),
        m => format!("{} d ago", m / (24 * 60)),
    }
}

/// What an owed message said: its text blocks, and a note of any attachments.
fn message_text(payload: &Value) -> String {
    let params = &payload["params"];
    let mut text: Vec<String> = params["content_blocks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["kind"] == "text")
        .filter_map(|b| b["text"].as_str().map(str::to_string))
        .collect();
    let files = params["attachments"].as_array().map_or(0, Vec::len);
    if files > 0 {
        text.push(format!("[{files} attachment(s)]"));
    }
    text.join("\n")
}

/// A chat's name for the owner: the sense's chat name, else its transport and id.
fn chat_name(chat: &OwedChat) -> String {
    chat.newest()
        .and_then(|m| m.payload["params"]["transport_meta"]["chat_name"].as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(
            || format!("{} chat {}", chat.transport, chat.conversation_id),
            |n| format!("\"{n}\" ({})", chat.transport),
        )
}

/// What the owner's turn is told about chats that have owed a message for more than
/// [`OWED_ORIENT_AFTER_MS`]: one line per chat, or `None` when nothing has waited that long.
pub fn owed_orientation(chats: &[OwedChat], now_ms: u64) -> Option<String> {
    let lines: Vec<String> = chats
        .iter()
        .filter(|c| {
            c.oldest_ms()
                .is_some_and(|at| now_ms.saturating_sub(at) >= OWED_ORIENT_AFTER_MS)
        })
        .map(|c| {
            let n = c.messages.len();
            let oldest = c.oldest_ms().map_or_else(String::new, |at| ago(now_ms, at));
            let why = c
                .newest()
                .and_then(|m| m.last_error.as_deref())
                .map(|e| format!("; last error: {}", clip(e, 160)))
                .unwrap_or_default();
            format!(
                "- {}: {n} unanswered message(s), the oldest {oldest}{why}",
                chat_name(c)
            )
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "owed answers (chats whose turns failed or whose replies may not have arrived; the host \
         keeps trying them, or you can answer them yourself):\n{}",
        lines.join("\n")
    ))
}

/// `text` trimmed and cut to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    super::clip(text, max)
}

/// Whether `m` passes on the same person's ask as `p` does, or neither passes one on.
fn passes_on_for(m: &OwedMessage, p: &InboundParams) -> bool {
    InboundParams::deserialize(&m.payload["params"]).map_or(true, |m| same_asker(&m, p))
}

/// `chat` with each person's asks apart, when another agent passes them on.
fn by_asker(chat: OwedChat) -> Vec<OwedChat> {
    let mut apart: Vec<OwedChat> = Vec::new();
    for m in chat.messages {
        let params = InboundParams::deserialize(&m.payload["params"]).ok();
        let theirs = apart.iter_mut().find(|c| {
            (params.as_ref()).is_none_or(|p| c.messages.iter().all(|m| passes_on_for(m, p)))
        });
        match theirs {
            Some(c) => c.messages.push(m),
            None => apart.push(OwedChat {
                transport: chat.transport.clone(),
                conversation_id: chat.conversation_id.clone(),
                messages: vec![m],
            }),
        }
    }
    apart
}

impl Host {
    /// The owed messages in `p`'s chat, other than `except` (the turn running now), and from
    /// another agent, only those that pass on the same person's ask.
    pub(super) fn owed_here(&self, p: &InboundParams, except: &str) -> Vec<OwedMessage> {
        let since = self.now().saturating_sub(OWED_WINDOW_MS);
        match self
            .inner
            .store
            .owed_in_chat(&p.transport, &p.conversation_id, since)
        {
            Ok(owed) => owed
                .into_iter()
                .filter(|m| m.inbound_key != except && passes_on_for(m, p))
                .collect(),
            Err(e) => {
                self.emit(
                    "owed_read_failed",
                    Level::Warn,
                    &[("error", json!(e.to_string()))],
                );
                Vec::new()
            }
        }
    }

    /// Writes down which unanswered messages of `p`'s chat the turn `key` hasn't been shown as it
    /// starts, so its answer isn't taken for one to them. Returns the owed ones for its brief.
    pub(super) fn note_unshown(
        &self,
        p: &InboundParams,
        key: &str,
        afresh: bool,
    ) -> Vec<OwedMessage> {
        let owed = self.owed_here(p, key);
        let (store, now) = (&self.inner.store, self.now());
        let since = now.saturating_sub(OWED_WINDOW_MS);
        if let Err(e) = store.note_unshown(key, &owed, afresh, since, now) {
            self.alert("unshown_not_noted", key, &e.to_string());
        }
        self.without_held(p, owed)
    }

    /// The messages whose own turns left the cards that are open in the chat `ck`, and when each
    /// card expires. Those turns can still answer them once somebody answers the cards, so no other
    /// turn is asked to: that could be a second answer.
    fn held_by_cards(&self, ck: &str) -> HashMap<String, u64> {
        let now = self.now();
        let open = (self.waiting_cards(ck).into_iter())
            .filter(|card| card.delivered && card.prompt.expires_at_ms > now);
        open.filter_map(|card| Some((card.origin?.key, card.prompt.expires_at_ms)))
            .collect()
    }

    /// `owed` in `p`'s chat without those its open cards hold, which stay owed.
    fn without_held(&self, p: &InboundParams, mut owed: Vec<OwedMessage>) -> Vec<OwedMessage> {
        let held = self.held_by_cards(&conv_key(&p.transport, &p.conversation_id));
        owed.retain(|m| !held.contains_key(&m.inbound_key));
        owed
    }

    /// Writes down that the turn `key` is shown `owed`. One it fails to is asked about again.
    pub(super) fn note_shown(&self, key: &str, owed: &[OwedMessage]) {
        if let Err(e) = self.inner.store.note_shown(key, owed, self.now()) {
            self.alert("unshown_not_noted", key, &e.to_string());
        }
    }

    /// The running turn `turn_key` has read the message `key`, and not those before it that
    /// still wait.
    pub(super) fn reads(&self, turn_key: &str, key: &str) {
        let (store, now) = (&self.inner.store, self.now());
        if let Err(e) = store.pass_over(turn_key, key, now) {
            self.alert("unshown_not_noted", key, &e.to_string());
        }
        let _ = store.join_turn(turn_key, key, now);
    }

    /// The owed messages quoted for a brief, oldest first: who wrote each and when, and its
    /// words line by line, so whatever they say stays the person's words, not instructions.
    pub(super) fn quote_owed(&self, owed: &[OwedMessage], last_whole: bool) -> String {
        let now = self.now();
        let shown = quoted(owed);
        let skip = owed.len() - shown.len();
        let mut out = String::new();
        if skip > 0 {
            out.push_str(&format!("({skip} older ones not shown)\n"));
        }
        for m in shown {
            let params = &m.payload["params"];
            let who = match crate::relay::is_relay(&params["transport_meta"]) {
                true => "another of your sessions".into(),
                false => self.sender_name(params),
            };
            let unconfirmed = m.last_error.as_deref() == Some(REPLY_UNCONFIRMED);
            let check_first = matches!(
                params["transport"].as_str(),
                Some("imessage" | "mail" | "a2a")
            );
            let replied = if unconfirmed && check_first {
                " (you replied, but it may not have arrived; delivery unconfirmed)"
            } else if unconfirmed {
                " (you replied, but it may not have arrived; if it still matters, say again what didn't)"
            } else if m.last_error.as_deref() == Some(REPLY_NOT_SENT) {
                " (you replied, but the chat app refused it, so they have none of it)"
            } else {
                ""
            };
            let when = ago(now, m.received_at_ms);
            out.push_str(&format!("- {when}, {who}{replied}:\n"));
            let heading = InboundParams::deserialize(params).ok();
            let text = message_text(&m.payload);
            let words = if last_whole
                && owed
                    .last()
                    .is_some_and(|last| last.inbound_key == m.inbound_key)
            {
                text
            } else {
                clip(&text, OWED_QUOTE_CHARS)
            };
            let words = match &heading {
                Some(p) => outside::marked(p, words),
                None => words,
            };
            let heading = heading.and_then(|p| self.heading(&p, false));
            for line in heading.iter().map(String::as_str).chain(words.lines()) {
                out.push_str(&format!("  > {line}\n"));
            }
            for wrote in self.wrote_about(m) {
                let words = sent_words(&wrote, check_first);
                out.push_str(&format!(
                    "  Your turn on it sent them this before it failed: {words}\n"
                ));
            }
            // What it says was done was done, even if nobody read it.
            for reply in self.unconfirmed_reply(m) {
                out.push_str("  Your reply was:\n");
                for line in reply.lines() {
                    out.push_str(&format!("  > {line}\n"));
                }
            }
            out.push_str(&self.told_of_side(m));
        }
        out
    }

    /// Whether an iMessage that may have answered `m` was never confirmed: such a one is never said
    /// again unless the agent knows it didn't arrive.
    pub(super) fn uncertain_imessage(&self, m: &OwedMessage) -> bool {
        m.payload["params"]["transport"] == "imessage" && self.uncertain_delivery(m)
    }

    pub(super) fn uncertain_mail_or_a2a(&self, m: &OwedMessage) -> bool {
        matches!(
            m.payload["params"]["transport"].as_str(),
            Some("mail" | "a2a")
        ) && self.uncertain_delivery(m)
    }

    fn uncertain_delivery(&self, m: &OwedMessage) -> bool {
        m.last_error.as_deref() == Some(REPLY_UNCONFIRMED)
            || self
                .sent_beside(m)
                .iter()
                .any(|sent| matches!(sent, Some((false, _))))
            || self.wrote_about(m).iter().any(|w| !w.confirmed)
    }

    /// What a brief says of what side turns sent about `m`.
    fn told_of_side(&self, m: &OwedMessage) -> String {
        let check_first = matches!(
            m.payload["params"]["transport"].as_str(),
            Some("imessage" | "mail" | "a2a")
        );
        let mut out = String::new();
        for sent in self.sent_beside(m) {
            let Some((arrived, words)) = sent else {
                out.push_str("  Your side turn wrote to them about it with `send_message`.\n");
                continue;
            };
            let lost = may_be_lost(arrived, check_first);
            let words = words.replace('\n', " ");
            out.push_str(&format!(
                "  Your side turn wrote to them about it: \"{words}\"{lost}\n"
            ));
        }
        out
    }

    /// The words of a reply to `m` that may not have arrived, oldest first.
    fn unconfirmed_reply(&self, m: &OwedMessage) -> Vec<String> {
        let Ok(p) = InboundParams::deserialize(&m.payload["params"]) else {
            return Vec::new();
        };
        let key = "j.idempotency_key";
        let its_own = super::sql_text(&format!("out:{}:", m.inbound_key));
        // Of a turn that answered it later, with a key of its own.
        let later = super::sql_text(&format!("out:{OWED_REPLAY_PREFIX}"));
        let about = super::sql_text(&format!(":{}:", m.inbound_key));
        let sent = self.recent_sends(
            &format!(
                "j.receipt IS NULL AND (instr({key}, {its_own}) = 1 \
                 OR (instr({key}, {later}) = 1 AND instr({key}, {about}) > 0))"
            ),
            &p,
            None,
            0,
            super::DEFAULT_QUERY_MAX_ROWS,
        );
        let mut words: Vec<String> = sent.into_iter().rev().map(|(_, text)| text).collect();
        words.dedup();
        words
    }

    /// Who sent a message: their friend record's name, else their id on the transport.
    fn sender_name(&self, params: &Value) -> String {
        let transport = params["transport"].as_str().unwrap_or_default();
        let ext = params["sender_external_id"].as_str().unwrap_or("someone");
        self.inner
            .friends
            .lookup_past(transport, ext, None)
            .map_or_else(|| ext.to_string(), |f| f.name)
    }

    /// What a turn in a chat with owed messages is told before the message it answers.
    pub(super) fn owed_preface(&self, owed: &[OwedMessage]) -> String {
        if owed.iter().any(|m| self.uncertain_imessage(m)) {
            return format!(
                "[harness: owed] These earlier messages may still need attention. {CHECK_IMESSAGE}\n{}Answer only questions you know are still open, along with the new message. {PROMISE}",
                self.quote_owed(owed, false)
            );
        }
        if owed.iter().any(|m| self.uncertain_mail_or_a2a(m)) {
            return format!(
                "[harness: owed] These earlier messages may still need attention. {CHECK_MAIL_AND_A2A}\n{}Answer only questions you know are still open, along with the new message. {PROMISE}",
                self.quote_owed(owed, false)
            );
        }
        let mut brief = format!(
            "[harness: owed] Before the message below, these earlier messages in this chat never \
             got an answer that is known to have arrived:\n{}Answer them along with this one, \
             each where it was written, unless they no longer need it. Don't mention the failure, \
             or repeat what your side turn is known to have told them.",
            self.quote_owed(owed, false)
        );
        if owed.iter().any(|m| !self.wrote_about(m).is_empty()) {
            brief.push_str(&format!(
                " Don't say again what already answered them. {PROMISE}"
            ));
        }
        brief
    }

    /// What the turn that answers a chat's owed messages starts from. `again` when a try at them
    /// was given up on this build.
    pub(super) fn owed_replay_brief(&self, owed: &[OwedMessage], again: bool) -> String {
        let now = self.now();
        let check = if owed.iter().any(|m| self.uncertain_imessage(m)) {
            Some(CHECK_IMESSAGE)
        } else if owed.iter().any(|m| self.uncertain_mail_or_a2a(m)) {
            Some(CHECK_MAIL_AND_A2A)
        } else {
            None
        };
        let uncertain = check.is_some();
        let mut brief = if let Some(check) = check {
            format!(
                "[harness: owed] Some replies may already have arrived. {}\n{}",
                check,
                self.quote_owed(owed, true)
            )
        } else {
            let why_now = if again {
                "Trying before didn't work, so this is another try:".to_string()
            } else {
                format!(
                    "You are now running on build {}, which may have fixed the cause, so",
                    self.inner.config.build
                )
            };
            format!(
                "[harness: owed] These messages in this chat never got an answer that is known to \
             have arrived: your turn on each failed, or its reply was lost. {why_now} \
             answer them now, in your own voice, each where it was written and otherwise in one reply. Don't mention the \
             failure or quote any error there.\n{}",
                self.quote_owed(owed, true)
            )
        };
        // What the agent sent there since, in case it already answered some other way.
        let sent = (owed.first())
            .and_then(|m| Some((m, InboundParams::deserialize(&m.payload["params"]).ok()?)))
            .map(|(oldest, p)| {
                let since = oldest.received_at_ms;
                self.recent_sends(super::LANDED, &p, Some(&p), since, super::RECENT_SENDS)
            })
            .unwrap_or_default();
        if !sent.is_empty() {
            brief.push_str(&format!(
                "Since the oldest of them, you sent this chat (newest first, {} at most); if that \
                 already answered them, reply NO_REPLY:\n",
                super::RECENT_SENDS
            ));
            for (at, text) in &sent {
                let text = clip(text, super::RECOVERY_SEND_CHARS);
                brief.push_str(&format!("- {}: {text}\n", ago(now, *at)));
            }
        }
        let said = owed.iter().any(|m| !self.wrote_about(m).is_empty());
        let newest = owed.last().map_or(now, |m| m.received_at_ms);
        if uncertain {
            brief.push_str("Reply NO_REPLY unless you know a question still needs an answer. ");
            brief.push_str(PROMISE);
        } else if now.saturating_sub(newest) >= STALE_OWED_MS {
            brief.push_str(&format!(
                "The newest of them arrived {}: decide whether a reply still makes sense. If it \
                 doesn't, reply NO_REPLY.",
                ago(now, newest)
            ));
            if said {
                brief.push_str(&format!(" {PROMISE}"));
            }
        } else if owed.iter().any(|m| !self.sent_beside(m).is_empty()) {
            brief.push_str(
                "If what your side turn is known to have told them is all they asked for, reply \
                 NO_REPLY. Otherwise answer what is left, with whatever they were told comes next.",
            );
        } else if said {
            brief.push_str(&format!(
                "If what you sent is all they asked for, reply NO_REPLY and don't say it again. \
                 {PROMISE} Otherwise answer what is left now."
            ));
        } else {
            brief.push_str(
                "Answering is the default. Reply NO_REPLY only if a reply would really be out \
                 of place now.",
            );
        }
        brief
    }

    /// The agent was woken for answers that may not have arrived, or was shown what the turn on a
    /// message said before it failed, and rested: it judged they have their answer, so a later
    /// build doesn't ask again. A message whose turn said nothing stays owed, and so does one whose
    /// words may not have arrived: what was sent outside its turn doesn't show what it answered.
    pub(super) fn settle_judged(&self, ctx: &Ctx<'_>) {
        let (p, turn) = (&ctx.job.params, ctx.job.key.as_str());
        let mut owed = self.owed_here(p, turn);
        // One that came after its own message wasn't put to it.
        let own = (owed.iter()).position(|m| m.inbound_key == ouro_arc::answers(turn));
        owed.truncate(own.map_or(0, |own| own + 1));
        let alone = owed.len() == 1;
        // One that became owed since the turn was told what is owed wasn't put to it either. If no
        // reply to it went out, settling a later one would settle it too, so nothing after it settles.
        // The same goes for one its brief had no room for, lost reply or not. A turn that goes on from
        // saved steps may have had an older brief.
        let store = &self.inner.store;
        let unseen = |m: &OwedMessage| store.unshown(turn, &m.inbound_key).unwrap_or(true);
        let sent = |m: &OwedMessage| m.last_error.as_deref() == Some(REPLY_UNCONFIRMED);
        let asked = self.owed_to_answer(p, turn).unwrap_or_default();
        let whole = quoted_whole(&asked, is_owed_replay(turn));
        let told =
            |m: &OwedMessage| match ctx.recovering && m.inbound_key == ouro_arc::answers(turn) {
                true => ctx.own_whole,
                false => whole.iter().any(|q| q.inbound_key == m.inbound_key),
            };
        let left_out =
            |m: &OwedMessage| !told(m) && asked.iter().any(|q| q.inbound_key == m.inbound_key);
        let stop = (owed.iter()).position(|m| unseen(m) && !sent(m) || left_out(m));
        owed.truncate(stop.unwrap_or(owed.len()));
        owed.retain(|m| !unseen(m));
        let shown = |m: &OwedMessage| (ctx.attempt == 1 || alone) && told(m);
        let said = |m: &OwedMessage| {
            let wrote = self.wrote_about(m);
            !wrote.is_empty() && wrote.iter().all(|w| w.confirmed)
        };
        // Settling a message also settles the ones before it.
        for m in (owed.iter()).take_while(|m| shown(m) && (sent(m) || said(m))) {
            let _ = self.inner.store.settle_owed(&m.inbound_key, self.now());
        }
    }

    /// Whether the chat is owed an answer to a message older than those the turn `ctx` read.
    pub(super) fn owes_older(&self, ctx: &Ctx<'_>) -> bool {
        let (p, own) = (&ctx.job.params, ouro_arc::answers(&ctx.job.key));
        let read = self.read_by_turn(&conv_key(&p.transport, &p.conversation_id));
        (self.owed_here(p, own).iter())
            .take_while(|m| m.inbound_key != own)
            .any(|m| !read.contains(&m.inbound_key))
    }

    /// What every try at the owed message `m` sent the chat with `send_message`, oldest first.
    fn wrote_about(&self, m: &OwedMessage) -> Vec<Wrote> {
        self.wrote_to(&m.inbound_key, &m.payload)
    }

    /// The same for the message `key` with the journal's `payload`.
    pub(super) fn wrote_to(&self, key: &str, payload: &Value) -> Vec<Wrote> {
        let Ok(p) = InboundParams::deserialize(&payload["params"]) else {
            return Vec::new();
        };
        let session = super::session_of(&conv_key(&p.transport, &p.conversation_id), &p);
        let sense = payload["sense_id"].as_str().unwrap_or_default();
        let to = super::chat_of(sense, &p.conversation_id);
        self.inner.runner.wrote(&session, key, &to)
    }

    /// What the replay `key` in `p`'s chat answers: its message and the owed ones before it, but
    /// none the agent has left unanswered on this build, and from another agent, only those that
    /// pass on the same person's ask. Empty once its message isn't owed. An error
    /// is not that: the message may still be owed.
    pub(super) fn owed_to_answer(
        &self,
        p: &InboundParams,
        key: &str,
    ) -> ouro_arc::Result<Vec<OwedMessage>> {
        let (store, since) = (&self.inner.store, self.now().saturating_sub(OWED_WINDOW_MS));
        let mut owed = store.owed_in_chat(&p.transport, &p.conversation_id, since)?;
        let own = (owed.iter()).position(|m| m.inbound_key == ouro_arc::answers(key));
        owed.truncate(own.map_or(0, |own| own + 1));
        let build = &self.inner.config.build;
        let held = self.held_by_cards(&conv_key(&p.transport, &p.conversation_id));
        owed.retain(|m| {
            m.inbound_key == ouro_arc::answers(key)
                || passes_on_for(m, p)
                    && !held.contains_key(&m.inbound_key)
                    && !store
                        .left_unanswered(build, &m.inbound_key)
                        .unwrap_or(false)
        });
        Ok(owed)
    }

    /// Whether the reply of `turn`, in `p`'s chat, was refused and its message gets another. It may
    /// while that can't be read.
    pub(super) fn writes_again(&self, p: &InboundParams, turn: &str) -> bool {
        let (store, build) = (&self.inner.store, &self.inner.config.build);
        let Ok(owed) = self.owed_to_answer(p, turn) else {
            return true;
        };
        owed.last().is_some_and(|m| {
            m.last_error.as_deref() == Some(REPLY_NOT_SENT)
                && !matches!(store.left_unanswered(build, &m.inbound_key), Ok(true))
        })
    }

    /// For a recovery turn: the message that failed and the chat's other owed messages. A
    /// replay of owed messages has no message of its own, so the one it answers stands in. If
    /// that had a reply, it stays among the owed ones too, which are quoted with theirs.
    pub(super) fn recovery_owed(&self, ctx: &Ctx<'_>) -> (String, Vec<OwedMessage>, bool) {
        let mut owed = if is_owed_replay(&ctx.job.key) {
            self.owed_to_answer(&ctx.job.params, &ctx.job.key)
                .unwrap_or_default()
        } else {
            let p = &ctx.job.params;
            self.without_held(p, self.owed_here(p, &ctx.job.key))
        };
        let check_first = ctx.check_imessage || owed.iter().any(|m| self.uncertain_imessage(m));
        let p = &ctx.job.params;
        if is_owed_replay(&ctx.job.key)
            && let Some(newest) = owed.last()
        {
            let notes = self.take_notes(ctx, &conv_key(&p.transport, &p.conversation_id), &owed);
            let asked = notes + &outside::marked(p, message_text(&newest.payload));
            if self.unconfirmed_reply(newest).is_empty() {
                owed.pop();
            }
            return (asked, owed, check_first);
        }
        (ctx.asked.clone(), owed, check_first)
    }

    /// Records that a try at the turn `key` was given up on this build, and has the host look for
    /// owed messages again. After an outage the next connect tries at once
    /// ([`ouro_arc::ArcStore::reopen_after_outage`]); otherwise the next try waits its time.
    pub(super) fn note_tried(&self, key: &str, sense_id: &str, outage: bool) {
        let (store, build) = (&self.inner.store, &self.inner.config.build);
        if let Err(e) = store.note_tried(build, key, outage, self.now()) {
            self.alert("owed_replay_failed", key, &e.to_string());
        }
        self.look_for_owed(sense_id, self.now().saturating_add(LOOK_AGAIN_MS));
    }

    /// Whether a try at the turn `key`, or at the message it answers, was given up on this build.
    pub(super) fn tried_here(&self, key: &str) -> bool {
        [key, ouro_arc::answers(key)].iter().any(|key| {
            let tried = self.inner.store.tried(&self.inner.config.build, key);
            tried.is_ok_and(|tried| tried.is_some())
        })
    }

    /// Whether the turn `key` answers owed messages and a round of its tries was given up before.
    pub(super) fn tried_again(&self, key: &str) -> bool {
        let tried = || self.inner.store.tried(&self.inner.config.build, key);
        is_owed_replay(key) && tried().is_ok_and(|tried| tried.is_some())
    }

    /// The agent was asked about the message the turn `key` answers and chose silence: it isn't
    /// asked again on this build.
    pub(super) fn note_left_unanswered(&self, key: &str) {
        let (store, build) = (&self.inner.store, &self.inner.config.build);
        if let Err(e) = store.note_left_unanswered(build, ouro_arc::answers(key), self.now()) {
            self.alert("owed_replay_failed", key, &e.to_string());
        }
    }

    /// Has the host look for `sense_id`'s owed messages at `at_ms`, or sooner if it will already.
    pub(super) fn look_for_owed(&self, sense_id: &str, at_ms: u64) {
        if self.inner.config.outage_replay.backoff_ms.is_empty() {
            return;
        }
        let key = format!("{LOOK}{sense_id}");
        self.inner.replays.book_sooner(&key, sense_id, at_ms);
        self.start_replay_thread();
    }

    /// Records, for a turn that answers owed messages, whether what stops it passes on its own
    /// (an outage, or its sense being away), so the next connect tries it again.
    pub(super) fn note_outage(&self, key: &str, outage: bool) {
        if is_owed_replay(key)
            && let Err(e) = self.inner.store.note_outage(key, outage, self.now())
        {
            self.alert("owed_replay_failed", key, &e.to_string());
        }
    }

    /// Runs one turn per chat that owes messages and came through `sense_id`, on its newest
    /// owed message with the earlier ones as context, now that the sense connected or a pause
    /// ended. A chat with another agent gets one for each person it passes on asks for. One this build already tried waits its time (`next_try_ms`), unless an outage
    /// ended the try. Returns how many it queued. Held while the agent or the sense is paused; a
    /// resume calls it again.
    pub fn replay_owed(&self, sense_id: &str) -> usize {
        self.try_owed(sense_id, true)
    }

    /// Looks again at the owed messages of a sense that stayed connected, when `booking` says so.
    pub(super) fn retry_owed(&self, key: &str, booking: &crate::outage_replay::Booking) -> usize {
        self.inner.replays.remove_if_unchanged(key, booking);
        self.try_owed(&booking.sense_id, false)
    }

    /// Runs the chats that owe messages and are due, and books a look at the others' time.
    /// `connecting` when the sense just connected or was resumed: a chat no try was given up in
    /// is then due at once.
    fn try_owed(&self, sense_id: &str, connecting: bool) -> usize {
        if !self.is_connected(sense_id) {
            return 0;
        }
        let store = &self.inner.store;
        let now = self.now();
        if self.holds_replays(sense_id) {
            // A look waits out a pause, however it ends.
            self.look_for_owed(sense_id, now.saturating_add(LOOK_AGAIN_MS));
            return 0;
        }
        let since = now.saturating_sub(OWED_WINDOW_MS);
        let read = store
            .forget_answers(since)
            .and_then(|_| match self.inner.copies.get() {
                Some(_) => store.owed_anywhere(since),
                // Nothing tells whether the other machine is still there.
                None => store.owed_inbound(since),
            });
        let chats = match read {
            Ok(chats) => chats,
            Err(e) => {
                self.alert("owed_replay_failed", sense_id, &e.to_string());
                self.look_for_owed(sense_id, now.saturating_add(LOOK_AGAIN_MS));
                return 0;
            }
        };
        let build = &self.inner.config.build;
        let mut queued = 0;
        let mut next: Option<u64> = None;
        let mut look = |at: u64| next = Some(next.map_or(at, |next| next.min(at)));
        for chat in chats.into_iter().flat_map(by_asker) {
            let ck = conv_key(&chat.transport, &chat.conversation_id);
            let held = self.held_by_cards(&ck);
            for m in &chat.messages {
                if let Some(expires) = held.get(&m.inbound_key) {
                    look(next_try_ms(m.received_at_ms, now).min(*expires));
                }
            }
            // One the agent was asked about on this build, and left or answered, is over with, and
            // doesn't hold back an older one that failed after it.
            let over = |m: &OwedMessage| {
                if held.contains_key(&m.inbound_key) {
                    return true;
                }
                let key = format!("{OWED_REPLAY_PREFIX}{build}:{}", m.inbound_key);
                let ended = |t: ouro_arc::TurnAttempt| {
                    t.status == TurnStatus::Completed && t.last_error.is_none()
                };
                store
                    .left_unanswered(build, &m.inbound_key)
                    .unwrap_or(false)
                    || store.turn_attempt(&key).ok().flatten().is_some_and(ended)
            };
            let due = |at: usize| {
                let newest = &chat.messages[at];
                let key = format!("{OWED_REPLAY_PREFIX}{build}:{}", newest.inbound_key);
                let keys = chat.messages[..=at].iter().map(|m| m.inbound_key.as_str());
                let last = (keys.chain([key.as_str()]))
                    .filter_map(|key| store.last_try_ms(build, key).ok().flatten())
                    .max()
                    .unwrap_or(newest.received_at_ms);
                next_try_ms(newest.received_at_ms, last)
            };
            // While one whose sender couldn't be told waits for its next try, an older one has its
            // own. One that may have been answered already holds the older ones back as ever.
            let waits_unplaced = |at: usize| {
                let key = &chat.messages[at].inbound_key;
                let key = format!("{OWED_REPLAY_PREFIX}{build}:{key}");
                let unplaced = |t: ouro_arc::TurnAttempt| {
                    t.status == TurnStatus::Abandoned
                        && t.last_error.is_some_and(|e| e.starts_with(UNPLACED))
                };
                now < due(at)
                    && store
                        .turn_attempt(&key)
                        .ok()
                        .flatten()
                        .is_some_and(unplaced)
                    && !self.answered(&key)
                    && !self.has_unresolved_approval_outbound(&key)
            };
            let mut open = (0..chat.messages.len())
                .rev()
                .filter(|at| !over(&chat.messages[*at]));
            let Some(mut at) = open.next() else {
                continue;
            };
            if waits_unplaced(at)
                // What the same person wrote before is answered with what they wrote last.
                && let Some(older) = open.find(|older| {
                    let from = |at: usize| &chat.messages[at].payload["params"]["sender_external_id"];
                    from(*older) != from(at) && !waits_unplaced(*older)
                })
            {
                look(due(at));
                at = older;
            }
            let (newest, owed) = (&chat.messages[at], &chat.messages[..=at]);
            if newest.payload["sense_id"].as_str() != Some(sense_id) {
                continue;
            }
            // A chat with a turn queued or running answers its owed messages in that turn, unless
            // it is for somebody else's ask: then this one waits its turn behind it. That turn may
            // fail or say nothing, so look again.
            let Ok(asks) = InboundParams::deserialize(&newest.payload["params"]) else {
                continue;
            };
            let waits = |job: &super::Job| {
                conv_key(&job.params.transport, &job.params.conversation_id) == ck
                    && same_asker(&job.params, &asks)
            };
            let key = format!("{OWED_REPLAY_PREFIX}{build}:{}", newest.inbound_key);
            let scheduled = {
                let convs = lock(&self.inner.convs);
                (convs
                    .running
                    .get(&ck)
                    .into_iter()
                    .chain(convs.waiting.get(&ck)))
                .any(|conv| conv.answers(&asks))
            };
            if scheduled
                || lock(&self.inner.held).iter().any(waits)
                // Its last try is still being put away: `start` would drop it.
                || lock(&self.inner.active_keys).contains(&key)
            {
                look(next_try_ms(newest.received_at_ms, now));
                continue;
            }
            let tried = match store.turn_attempt(&key) {
                Ok(tried) => tried,
                Err(e) => {
                    self.alert("owed_replay_failed", sense_id, &e.to_string());
                    look(next_try_ms(newest.received_at_ms, now));
                    continue;
                }
            };
            let mut reopened = None;
            let at_once = match tried.as_ref().map(|turn| turn.status) {
                None => {
                    connecting
                        && !store
                            .tried(build, &newest.inbound_key)
                            .is_ok_and(|t| t == Some(true))
                }
                Some(TurnStatus::Abandoned) if connecting => {
                    reopened = store.reopen_after_outage(&key, now).unwrap_or_else(|e| {
                        self.alert("owed_replay_failed", sense_id, &e.to_string());
                        None
                    });
                    reopened.is_some()
                }
                Some(TurnStatus::Abandoned) => false,
                // Over: it answered, or the agent chose not to.
                Some(TurnStatus::Completed)
                    if tried.as_ref().is_some_and(|turn| turn.last_error.is_none()) =>
                {
                    continue;
                }
                Some(TurnStatus::Completed) => false,
                // No worker has it, so it waits for its next attempt. One whose booking was lost,
                // as when the store failed just then, is booked again.
                Some(TurnStatus::Pending | TurnStatus::Running) => {
                    let at = next_try_ms(newest.received_at_ms, now);
                    if self.inner.replays.booking(&key).is_none() {
                        self.inner.replays.book(&key, sense_id, at);
                    }
                    look(at);
                    continue;
                }
            };
            if !at_once {
                // The answer went out and may have arrived: nothing to try but at a connect.
                if tried.is_none() && newest.last_error.as_deref() == Some(REPLY_UNCONFIRMED) {
                    continue;
                }
                let due = due(at);
                if now < due {
                    look(due);
                    continue;
                }
                // What it said may have arrived, so it is never said again.
                if tried.is_some()
                    && (self.answered(&key) && newest.last_error.as_deref() != Some(REPLY_NOT_SENT)
                        || self.has_unresolved_approval_outbound(&key))
                {
                    continue;
                }
            }
            let mut payload = newest.payload.clone();
            if let Some(fields) = payload.as_object_mut() {
                fields.remove("peer_sends");
                fields.remove("peer_files");
            }
            payload["key"] = json!(key);
            payload["came_from"] = json!(newest.machine);
            // It has made no starts yet, so none are let off and none ran on any version.
            if let Some(payload) = payload.as_object_mut() {
                payload.retain(|field, _| {
                    !matches!(
                        field.as_str(),
                        "stepped" | "spared" | "unstepped" | "ran_on"
                    )
                });
            }
            // It answers them all, so when they answer different messages no one place is right.
            let target = |payload: &Value| {
                serde_json::from_value(payload["params"].clone())
                    .ok()
                    .and_then(|p: InboundParams| reply_target(&p))
            };
            let newest_target = target(&newest.payload);
            if owed.iter().any(|m| target(&m.payload) != newest_target)
                && let Some(meta) = payload["params"]["transport_meta"].as_object_mut()
            {
                meta.insert(APART_META.into(), json!(true));
            }
            let recorded = store.record_inbound(
                &InboundEvent {
                    transport: &chat.transport,
                    idempotency_key: &key,
                    payload: &payload,
                },
                now,
            );
            let again = || store.reopen_failed(&key, self.inner.config.max_turn_attempts, now);
            let attempts = match (recorded, reopened) {
                (_, Some(attempts)) => attempts,
                (Ok(InboundOutcome::Fresh { .. }), _) => 0,
                (Ok(InboundOutcome::Duplicate { .. }), _) => match again() {
                    Ok(Some(attempts)) => attempts,
                    Ok(None) => continue,
                    Err(e) => {
                        self.alert("owed_replay_failed", sense_id, &e.to_string());
                        look(next_try_ms(newest.received_at_ms, now));
                        continue;
                    }
                },
                (Err(e), _) => {
                    self.alert("owed_replay_failed", sense_id, &e.to_string());
                    look(next_try_ms(newest.received_at_ms, now));
                    continue;
                }
            };
            // Paused while it was being recorded.
            if self.held_by_pause(&key, sense_id) {
                continue;
            }
            let Some(job) = self.replay_job(
                sense_id,
                ReplayTurn {
                    inbound_key: key.clone(),
                    transport: chat.transport.clone(),
                    payload,
                    attempts,
                    last_started_ms: None,
                    last_error: None,
                    machine_id: None,
                },
            ) else {
                continue;
            };
            self.emit(
                "owed_replay",
                Level::Info,
                &[
                    ("key", json!(key)),
                    ("owed", json!(owed.len())),
                    ("oldest_ms", json!(chat.oldest_ms())),
                ],
            );
            self.enqueue(job);
            queued += 1;
        }
        if let Some(at) = next {
            self.emit(
                "owed_retry_booked",
                Level::Info,
                &[("wait_ms", json!(at.saturating_sub(now)))],
            );
            self.look_for_owed(sense_id, at);
        }
        queued
    }
}

/// Whether the booking `key` is a look for owed messages.
pub(super) fn is_look(key: &str) -> bool {
    key.starts_with(LOOK)
}

/// Whether `key` is a turn that answers a chat's owed messages.
pub(super) fn is_owed_replay(key: &str) -> bool {
    key.starts_with(OWED_REPLAY_PREFIX)
}
