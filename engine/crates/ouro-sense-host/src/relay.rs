//! One voice per chat: a message another of the agent's sessions wants a person to get goes out
//! through the turn running in that person's chat, so the two don't talk past each other.
//!
//! [`crate::host::Host::relay`] puts the message in that turn's context before its next step, so
//! the turn says it in its own next message. It costs no model turn of its own, ever: what the
//! turn ends without saying (it never read it, rested, failed, or waits on an approval) is sent
//! as written, once, right after it. So is a message from a session trusted below the person the
//! turn answers, which the turn never reads. When the turn read it and wrote something without
//! it, or a message holding it may not have arrived, the agent is woken to judge
//! ([`crate::runner::TurnRunner::left_out`]), once no send still being tried and no failed
//! turn's next attempt can say it. A message that may not have arrived wakes it once: see
//! [`IN_DOUBT`].
//!
//! With no turn in the chat, relay declines with [`Relayed::NoRunningTurn`] and journals nothing,
//! and the caller sends the message itself.
//!
//! A handed message is journaled like an inbound one, under the key its direct send would have
//! used, so a retry or a restart never says it twice. It is marked `transport_meta.relay`, so it
//! is never taken for the person's words.

use ouro_core::exec::Trust;
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde_json::{Value, json};

/// The `transport_meta` key marking a relayed item, holding the session it came from.
pub const RELAY_META: &str = "relay";

/// What starts the journal key of a handed message, before its send's own key.
const KEY_PREFIX: &str = "relay:";

/// What a turn reads first of a handed message.
const HEAD: &str = "[from your session ";

/// How the id of a task starts that wakes the agent about a message it may have said already: one
/// held by a reply that may not have arrived, or left out after that. What its session hands to
/// a chat wakes nobody when it ends in doubt again, or every lost reply could bring another copy.
pub const IN_DOUBT: &str = "in-doubt-";

/// What a turn tried again reads when its saved steps hold a handed message ([`holds_handed`])
/// that it wrote nothing after: the host didn't leave that one with it, so saying it too would
/// tell the person twice. One it did write after waits for it.
pub const SEEN_TO: &str = "What another of your sessions gave you to say here, above, since you \
     last wrote to them is seen to apart from this turn now. Leave it out.";

/// What [`crate::host::Host::relay`] did with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relayed {
    /// The chat's turn has it, or it goes out right after that turn.
    Handed,
    /// No turn is running in the chat; nothing was journaled, so the caller sends it.
    NoRunningTurn,
    /// The same item was handed over before; nothing new happened.
    AlreadyHanded,
}

/// A message from the agent's session `from` to a chat, sent under `key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handed<'a> {
    pub from: &'a str,
    pub text: &'a str,
    /// The message it answers inline.
    pub in_reply_to: Option<&'a str>,
    pub key: &'a str,
}

/// What the message sent under `key` is journaled as when it is handed over.
pub(crate) fn journal_key(key: &str) -> String {
    format!("{KEY_PREFIX}{key}")
}

impl<'a> Handed<'a> {
    /// The handed message `p` journals, if it is one.
    pub fn of(p: &'a InboundParams) -> Option<Self> {
        let relay = p.transport_meta.get(RELAY_META)?;
        let [ContentBlock::Text { text }] = &p.content_blocks[..] else {
            return None;
        };
        Some(Self {
            from: relay["from"].as_str()?,
            text: text.split_once('\n')?.1,
            in_reply_to: relay["in_reply_to"].as_str(),
            key: p.idempotency_key.strip_prefix(KEY_PREFIX)?,
        })
    }

    pub fn journal_key(&self) -> String {
        journal_key(self.key)
    }

    pub fn meta(&self, trust: Trust) -> Value {
        json!({"from": self.from, "in_reply_to": self.in_reply_to, "trust": trust.as_str()})
    }

    /// The trust of the session that wrote the message `p` journals. A message an older build
    /// journaled doesn't say, so it gets the least that may hand one over.
    pub(crate) fn trust_of(p: &InboundParams) -> Trust {
        let trust = p.transport_meta[RELAY_META]["trust"].as_str();
        trust.and_then(Trust::parse).unwrap_or(Trust::Friend)
    }

    /// Whether an earlier copy may have arrived: its session was woken about that ([`IN_DOUBT`]).
    pub fn in_doubt(&self) -> bool {
        let task = self.from.strip_prefix("scheduled:");
        task.is_some_and(|id| id.starts_with(IN_DOUBT))
    }

    /// The words the chat's turn reads: one line saying what this is, then the message.
    pub fn framed(&self) -> String {
        if self.in_doubt() {
            return self.headed(
                "the person here didn't write it and may already have it, from a message that \
                 may not have arrived. If they do, leave it out of your next message, and it \
                 comes back to you later. If not, say it there, in these words where you can. If \
                 you send none, it goes out as written.",
            );
        }
        self.headed(
            "the person here didn't write it and hasn't seen it. Say it in your next message, in \
             these words where you can; if you send none, it goes out as written, and if you \
             leave it out, it comes back to you later.",
        )
    }

    /// The words it reads instead once the message has gone out some other way.
    pub(crate) fn went(&self) -> String {
        self.headed("it has gone out since, so they have it. Don't send it again.")
    }

    /// Whether `text` says it: its words in a row, as whole sentences, however they are set.
    /// "I'll check whether the flight is on time" doesn't say "The flight is on time", and nor
    /// does asking it. A sign or a mark inside a word or a number counts: "-5" isn't "5". One or
    /// two words turn up in other answers ("yes"), so they must be all `text` says (Slugger,
    /// 2026-12-26, reviewing ouroboros#3830: a wrong "not said" costs one turn, a wrong "said"
    /// loses the message).
    pub(crate) fn is_said_in(&self, text: &str) -> bool {
        const AROUND: &[char] = &[
            '*', '_', '`', '"', '\'', '(', ')', '[', ']', '\u{201c}', '\u{201d}',
        ];
        const AFTER: &[char] = &['.', ',', '!', '?', ';', ':', '\u{2026}'];
        // Each word, and what ends a sentence there: `?`, any other end, or nothing.
        let words = |text: &str| -> Vec<(String, Option<char>)> {
            let text = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
            let mut all = Vec::new();
            for line in text.lines() {
                for raw in line.split_whitespace() {
                    let raw = raw.trim_start_matches(AROUND);
                    let word = raw.trim_end_matches(|c| AROUND.contains(&c) || AFTER.contains(&c));
                    let after = &raw[word.len()..];
                    let ends = after.contains(['.', '!', ':', '\u{2026}']).then_some('.');
                    if !word.is_empty() {
                        let asks = after.contains('?').then_some('?');
                        all.push((word.to_string(), asks.or(ends)));
                    }
                }
                if let Some((_, end)) = all.last_mut() {
                    end.get_or_insert('.');
                }
            }
            all
        };
        let own = self.text.split(crate::host::RAN_MARK).next();
        let (own, text) = (words(own.unwrap_or_default()), words(text));
        let Some((_, end)) = own.last() else {
            return false;
        };
        let whole = |(at, said): (usize, &[(String, Option<char>)])| {
            let starts = at == 0 || text[at - 1].1.is_some();
            let words = said.iter().zip(&own).all(|(said, own)| said.0 == own.0);
            words && starts && said.last().is_some_and(|last| last.1 == *end)
        };
        (own.len() > 2 || own.len() == text.len()) && text.windows(own.len()).enumerate().any(whole)
    }

    fn headed(&self, so: &str) -> String {
        let answers = self
            .in_reply_to
            .map(|id| format!(", answering message {id}"))
            .unwrap_or_default();
        format!(
            "{HEAD}{}, for this chat{answers}; {so}]\n{}",
            self.from, self.text
        )
    }
}

/// Whether `text` is a handed message as a turn reads it.
pub fn holds_handed(text: &str) -> bool {
    text.starts_with(HEAD)
}

/// Whether an inbound item was relayed from another session.
pub fn is_relay(transport_meta: &Value) -> bool {
    transport_meta.get(RELAY_META).is_some()
}
