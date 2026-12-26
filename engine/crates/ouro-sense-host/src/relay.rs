//! One voice per chat: a message another of the agent's sessions wants a person to get goes out
//! through the turn running in that person's chat, so the two don't talk past each other.
//!
//! [`crate::host::Host::relay`] puts the message in that turn's context before its next step, so
//! the turn says it in its own next message. It costs no model turn of its own, ever: what the
//! turn ends without saying (it never read it, rested, failed, or waits on an approval) is sent
//! as written, once, right after it. So is a message from a session trusted below the person the
//! turn answers, which the turn never reads. When the turn read it and wrote something without
//! it, the agent is woken to judge: [`crate::runner::TurnRunner::left_out`].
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
    /// journaled doesn't say, so it gets the least.
    pub(crate) fn trust_of(p: &InboundParams) -> Trust {
        let trust = p.transport_meta[RELAY_META]["trust"].as_str();
        trust.and_then(Trust::parse).unwrap_or(Trust::Stranger)
    }

    /// The words the chat's turn reads: one line saying what this is, then the message.
    pub fn framed(&self) -> String {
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

    /// Whether `text` holds its words, however either is punctuated or set.
    pub(crate) fn is_said_in(&self, text: &str) -> bool {
        let words = |text: &str| {
            let words = text.split(|c: char| !c.is_alphanumeric());
            let words = words.filter(|word| !word.is_empty());
            format!(" {} ", words.collect::<Vec<_>>().join(" ").to_lowercase())
        };
        let own = self.text.split(crate::host::RAN_MARK).next();
        let own = own.unwrap_or_default().trim();
        match words(own) {
            none if none.trim().is_empty() => text.contains(own),
            own => words(text).contains(&own),
        }
    }

    fn headed(&self, so: &str) -> String {
        let answers = self
            .in_reply_to
            .map(|id| format!(", answering message {id}"))
            .unwrap_or_default();
        format!(
            "[from your session {}, for this chat{answers}; {so}]\n{}",
            self.from, self.text
        )
    }
}

/// Whether an inbound item was relayed from another session.
pub fn is_relay(transport_meta: &Value) -> bool {
    transport_meta.get(RELAY_META).is_some()
}
