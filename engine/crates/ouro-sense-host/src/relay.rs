//! One voice per chat: a message another of the agent's sessions wants a person to get is
//! handed to the turn in that person's chat, never sent past it.
//!
//! A worker talking to the agent over MCP runs its turns in its own session. When such a turn
//! sends to a person's chat directly, two turns speak in that chat at once, neither knowing
//! what the other said: the person gets the same news twice, in an order that makes no sense.
//! [`crate::host::Host::relay`] instead puts the message in the chat as an item for the agent:
//!
//! - A turn running there takes it as guidance before its next step, so its reply covers it.
//! - Otherwise it starts a turn there (or waits behind the one starting), whose reply is the
//!   one message the person gets.
//!
//! The item is journaled like an inbound message, so it survives a restart, and it is marked
//! `transport_meta.relay`, so it never answers an approval or choice card or runs a control
//! phrase, whatever it says. Its turn runs with the lower of the person's trust and the
//! sending session's, and it joins a running turn only when the sender is trusted as much as
//! the person that turn answers.

use ouro_core::exec::Trust;
use serde_json::{Value, json};

/// The `transport_meta` key marking a relayed item, holding the session it came from.
pub const RELAY_META: &str = "relay";

/// What [`crate::host::Host::relay`] did with an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relayed {
    /// The chat's running turn took it before its next step.
    JoinedRunningTurn,
    /// It waits behind the chat's current turn and runs next, as its own turn.
    QueuedBehindTurn,
    /// It started a turn in the chat.
    StartedTurn,
    /// The same item was handed over before; nothing new happened.
    AlreadyHanded,
}

impl Relayed {
    pub fn status(&self) -> &'static str {
        match self {
            Self::JoinedRunningTurn => "joined_running_turn",
            Self::QueuedBehindTurn => "queued_behind_turn",
            Self::StartedTurn => "started_turn",
            Self::AlreadyHanded => "already_handed",
        }
    }
}

/// Whether an inbound item was relayed from another session.
pub fn is_relay(transport_meta: &Value) -> bool {
    transport_meta.get(RELAY_META).is_some()
}

/// The `transport_meta.relay` of an item `from` a session trusted at `trust`.
pub fn meta(from: &str, trust: Trust) -> Value {
    json!({"from": from, "trust": trust})
}

/// The most trust a relayed item's turn may run with: `None` for an item a person sent, and
/// `Stranger` for a relay whose trust can't be read.
pub fn trust_cap(transport_meta: &Value) -> Option<Trust> {
    let relay = transport_meta.get(RELAY_META)?;
    Some(
        relay
            .get("trust")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .unwrap_or(Trust::Stranger),
    )
}

/// The words the chat's turn reads for an item `from` another session.
pub fn framed(from: &str, text: &str) -> String {
    format!(
        "[handed to you by your session {from}; the person in this chat did not write this]\n\
         {text}\n\
         [You are the one voice in this chat. Tell them what they need from this, in your own \
         words and together with anything you are saying now. Leave out what you already told \
         them, and send nothing if it is covered. Send a link that expires at once.]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn statuses_name_what_happened() {
        let all = [
            Relayed::JoinedRunningTurn,
            Relayed::QueuedBehindTurn,
            Relayed::StartedTurn,
            Relayed::AlreadyHanded,
        ];
        let names: Vec<_> = all.iter().map(Relayed::status).collect();
        assert_eq!(
            names,
            [
                "joined_running_turn",
                "queued_behind_turn",
                "started_turn",
                "already_handed"
            ]
        );
    }

    #[test]
    fn a_relay_is_marked_and_framed_as_not_the_persons_words() {
        assert!(is_relay(&json!({"relay": {"from": "mcp:a:b"}})));
        assert!(!is_relay(&json!({"mode": "steer"})));
        assert_eq!(
            trust_cap(&json!({"relay": meta("mcp:a:b", Trust::Friend)})),
            Some(Trust::Friend)
        );
        assert_eq!(
            trust_cap(&json!({"relay": {"from": "mcp:a:b"}})),
            Some(Trust::Stranger)
        );
        assert_eq!(trust_cap(&json!({"mode": "steer"})), None);
        let words = framed("mcp:a:b", "here's the link");
        assert!(words.starts_with("[handed to you by your session mcp:a:b;"));
        assert!(words.contains("did not write this]\nhere's the link\n"));
    }
}
