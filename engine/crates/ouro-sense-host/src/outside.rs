//! Which senses bring words from outside the chat, and [`ouro_core::outside`]'s mark on them.
//!
//! In a chat, the person writes to the agent. An email or another agent's message is a document
//! somebody sent, and may quote anyone, so what it says is marked with who sent it.

use crate::identity::{asked_by, trust_of};
use crate::relay::is_relay;
use ouro_core::exec::Trust;
use ouro_core::outside::mark;
use ouro_sense_sdk::InboundParams;

/// The transports a person talks to the agent on: their words are a request, so none is marked.
/// A new sense goes here or in [`source`]; `outside_text_is_marked_wherever_it_enters` fails
/// until it does.
pub const CHATS: &[&str] = &["ahp", "imessage", "teams", "telegram", "voice_pstn"];

/// Where a message's words came from, on a transport that brings them from outside.
pub fn source(transport: &str, sender: &str) -> Option<String> {
    match transport {
        "mail" => Some(format!("an email from {sender}")),
        "a2a" => Some(format!("a message from another agent, {sender}")),
        _ => None,
    }
}

/// `words`, which `p` brought, marked when they are from outside.
pub(crate) fn marked(p: &InboundParams, words: String) -> String {
    // The mail sense's own notice about an email it holds back, and what another of the agent's
    // sessions hands over, are the agent's side speaking.
    let ours = p.transport_meta["placement"] == "screener" || is_relay(&p.transport_meta);
    if ours || words.trim().is_empty() {
        return words;
    }
    match source(&p.transport, &p.sender_external_id) {
        Some(from) => mark(&(from + &passed_on(p)), &words),
        None => words,
    }
}

/// Whose ask another agent says `p` passes on, as the end of where it came from.
fn passed_on(p: &InboundParams) -> String {
    let Some(asked) = asked_by(p) else {
        return String::new();
    };
    let mut said = format!(
        ", who says {} asked for this",
        asked.name.as_deref().unwrap_or("someone")
    );
    if let Some(chat) = &asked.chat {
        said.push_str(&format!(" in {chat}"));
    }
    if let Some(id) = &asked.message {
        said.push_str(&format!(" (message {id})"));
    }
    said.push_str(match trust_of(&asked) {
        _ if asked.trust.is_none() => " and not how far it trusts them",
        Trust::Family => " and trusts them as family",
        Trust::Friend | Trust::Own => " and trusts them as a friend",
        Trust::Acquaintance => " and trusts them as an acquaintance",
        Trust::Stranger => " and trusts them as a stranger",
    });
    said
}
