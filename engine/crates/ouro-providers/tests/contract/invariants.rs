//! What every provider requires of the messages it is sent, checked locally. Each rule here
//! is one a live provider has enforced with HTTP 400: Anthropic refuses blank text, a
//! `tool_use` with no `tool_result` right after it, a result with no call, an id outside
//! `[A-Za-z0-9_-]` or used twice, tool input that is not an object, an image over 10 MB of
//! base64, an image that is not JPEG, PNG, GIF or WebP (OpenAI refuses those too), a thinking
//! signature from another route, and a block type or media handle it does not know.

use ouro_core::message::{ContentBlock, Message, Role, is_blank, media_source};
use std::collections::HashSet;

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Every way `messages` breaks a provider rule, as one line each; empty when it is sendable.
pub fn violations(messages: &[Message]) -> Vec<String> {
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    let mut waiting: Vec<String> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if m.content.is_empty() {
            out.push(format!("message {i} has no content"));
        }
        if m.role == Role::Assistant && !waiting.is_empty() {
            out.push(format!(
                "message {i}: tool calls {waiting:?} have no result before it"
            ));
            waiting.clear();
        }
        let mut results_done = false;
        let later_text = messages[i + 1..].iter().any(|n| {
            n.role == Role::User
                && (n.content.iter()).any(|b| !matches!(b, ContentBlock::ToolResult { .. }))
        });
        for (b, block) in m.content.iter().enumerate() {
            let at = format!("message {i} block {b}");
            match block {
                b if b.is_thinking() && later_text => {
                    out.push(format!("{at}: thinking from an earlier turn"));
                }
                ContentBlock::Media { mime_type, .. }
                    if !["image/jpeg", "image/png", "image/gif", "image/webp"]
                        .contains(&mime_type.as_str()) =>
                {
                    out.push(format!("{at}: image type {mime_type} providers refuse"));
                }
                ContentBlock::Text { text, .. } | ContentBlock::CompactionSummary { text, .. }
                    if is_blank(text) =>
                {
                    out.push(format!("{at}: blank text"));
                }
                ContentBlock::Unknown(value) => {
                    out.push(format!(
                        "{at}: block type {} no provider knows",
                        value["type"]
                    ));
                }
                ContentBlock::Media {
                    handle, mime_type, ..
                } if media_source(handle, mime_type).is_none() => {
                    out.push(format!("{at}: media handle that can't be loaded"));
                }
                ContentBlock::Media { handle, .. } if handle.len() > 10_000_000 => {
                    out.push(format!("{at}: image over 10 MB of base64"));
                }
                ContentBlock::ToolUse { id, input, .. } => {
                    if m.role != Role::Assistant {
                        out.push(format!("{at}: tool call {id:?} in a user message"));
                    }
                    if !valid_id(id) {
                        out.push(format!("{at}: tool call id {id:?} is not [A-Za-z0-9_-]+"));
                    }
                    if !ids.insert(id.clone()) {
                        out.push(format!("{at}: tool call id {id:?} is used twice"));
                    }
                    if !input.is_object() {
                        out.push(format!("{at}: tool call {id:?} input is not an object"));
                    }
                    waiting.push(id.clone());
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    if is_blank(content) {
                        out.push(format!("{at}: blank tool result"));
                    }
                    if results_done {
                        out.push(format!("{at}: tool result after other content"));
                    }
                    match waiting.iter().position(|w| w == tool_use_id) {
                        Some(p) => {
                            waiting.remove(p);
                        }
                        None => out.push(format!(
                            "{at}: tool result {tool_use_id:?} answers no call in the message before"
                        )),
                    }
                }
                _ => results_done = m.role == Role::User,
            }
        }
        if m.role == Role::User && !waiting.is_empty() {
            out.push(format!(
                "message {i}: tool calls {waiting:?} have no result in it"
            ));
            waiting.clear();
        }
    }
    if !waiting.is_empty() {
        out.push(format!(
            "the request ends with unanswered tool calls {waiting:?}"
        ));
    }
    out
}
