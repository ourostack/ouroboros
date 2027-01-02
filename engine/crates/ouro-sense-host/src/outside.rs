//! Which senses bring words from outside the chat, and [`ouro_core::outside`]'s mark on them.
//!
//! In a chat, the person writes to the agent. An email or another agent's message is a document
//! somebody sent, and may quote anyone, so what it says is marked with who sent it.

use crate::{identity, relay::is_relay};
use ouro_core::outside::mark;
use ouro_sense_sdk::{ContentBlock, InboundParams};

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

/// `words`, which `p` brought, marked when they are from outside. Whose ask another agent says it
/// passes on is part of where they came from: that agent chose those words too.
pub(crate) fn marked(p: &InboundParams, words: String) -> String {
    // The mail sense's own notice about an email it holds back, and what another of the agent's
    // sessions hands over, are the agent's side speaking.
    let ours = p.transport_meta["placement"] == "screener" || is_relay(&p.transport_meta);
    if ours || words.trim().is_empty() {
        return words;
    }
    match source(&p.transport, &p.sender_external_id) {
        Some(mut from) => {
            if let Some(asked) = identity::asked_by(p) {
                from = format!("{from}, which says {}", identity::passed_on(&asked));
            }
            mark(&from, &words)
        }
        None => words,
    }
}

/// [`marked`] for each text `p` holds, before other messages or the harness's lines join it.
pub(crate) fn mark_texts(p: &mut InboundParams) {
    let mut blocks = std::mem::take(&mut p.content_blocks);
    for block in &mut blocks {
        if let ContentBlock::Text { text } = block {
            *text = marked(p, std::mem::take(text));
        }
    }
    p.content_blocks = blocks;
}
