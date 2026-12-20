//! One voice per chat, where it matters: a message another of the agent's sessions wants a
//! person to get joins the turn running in that person's chat, so the two don't talk past
//! each other.
//!
//! A worker talking to the agent over MCP runs its turns in its own session. When a turn is
//! running in the chat it sends to, a direct send lands beside that turn's reply, neither
//! knowing what the other said. [`crate::host::Host::relay`] instead gives the message to that
//! turn as guidance before its next step, so its reply covers it.
//!
//! When no turn there can take it (none is running, the running turn answers someone else or
//! has stopped taking guidance, or the sender is trusted below the person it answers), relay
//! declines with [`Relayed::NoRunningTurn`] and journals nothing, and the caller sends the
//! message itself. It never starts a turn or waits behind one: the worker's words would then
//! depend on a turn that might fail, and the worker would be told they were delivered.
//!
//! A joined item is journaled like an inbound message and settles with the turn that took it.
//! It is marked `transport_meta.relay`, so it never answers an approval card or runs a control
//! phrase, whatever it says.

use ouro_core::exec::Trust;
use serde_json::{Value, json};

/// The `transport_meta` key marking a relayed item, holding the session it came from.
pub const RELAY_META: &str = "relay";

/// What [`crate::host::Host::relay`] did with an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relayed {
    /// The chat's running turn took it before its next step.
    JoinedRunningTurn,
    /// No turn in the chat could take it; nothing was journaled, so the caller sends it.
    NoRunningTurn,
    /// The same item was handed over before; nothing new happened.
    AlreadyHanded,
}

impl Relayed {
    pub fn status(&self) -> &'static str {
        match self {
            Self::JoinedRunningTurn => "joined_running_turn",
            Self::NoRunningTurn => "no_running_turn",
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
        "[handed to you by your session {from}; the person in this chat did not write this]\n{text}"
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
            Relayed::NoRunningTurn,
            Relayed::AlreadyHanded,
        ];
        let names: Vec<_> = all.iter().map(Relayed::status).collect();
        assert_eq!(
            names,
            ["joined_running_turn", "no_running_turn", "already_handed"]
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
        assert!(words.ends_with("did not write this]\nhere's the link"));
    }
}
