//! Provider-native message IR. Nothing here borrows an OpenAI chat-completion shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

/// Anthropic-style cache breakpoint; adapters map it to each provider's native mechanism.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: String,
}

impl CacheControl {
    pub fn ephemeral() -> Self {
        Self {
            kind: "ephemeral".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// `kind` of a compaction summary: written by a model, or the deterministic non-LLM fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionKind {
    Llm,
    Mechanical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<ContentBlock>,
    },
    /// Opaque, signed provider thinking that must round-trip losslessly.
    Thinking {
        provider: String,
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        provider: String,
        data: String,
    },
    Media {
        handle: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
    ToolReference {
        tool_name: String,
    },
    CompactionSummary {
        kind: CompactionKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        text: String,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: None,
        }
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    pub fn tool_result(id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error,
            cache_control: None,
            media: Vec::new(),
        }
    }

    pub fn tool_result_with_media(
        id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
        media: Vec<ContentBlock>,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error,
            cache_control: None,
            media,
        }
    }

    pub fn media(
        handle: impl Into<String>,
        mime_type: impl Into<String>,
        alt_text: Option<String>,
    ) -> Self {
        Self::Media {
            handle: handle.into(),
            mime_type: mime_type.into(),
            alt_text,
        }
    }

    pub fn is_thinking(&self) -> bool {
        matches!(self, Self::Thinking { .. } | Self::RedactedThinking { .. })
    }
}

/// What a provider is sent for a tool result with no text, since providers refuse blank text.
pub const EMPTY_TOOL_RESULT: &str = "(no output)";

/// Whether `text` is blank: empty or only whitespace. Providers refuse blank text blocks.
pub fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// What a provider is sent as the result of a stored tool call that never got one (a call
/// left waiting on an approval when the person moved on, say): providers refuse a call
/// without its result.
pub const UNANSWERED_TOOL_CALL: &str = "(no result: this call was never answered)";

/// The image types every provider takes; Anthropic and OpenAI refuse others (HEIC, say).
const SENDABLE_IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// The note sent in place of an image or file a provider would not take.
pub(crate) fn media_note(mime_type: &str, alt_text: Option<&str>, why: &str) -> ContentBlock {
    ContentBlock::text(format!(
        "[{mime_type} left out: {}]",
        alt_text.unwrap_or(why)
    ))
}

/// The block as a provider may be sent it, or `None` when there is nothing to send: blank text
/// and blank summaries go, a tool call's input is always a JSON object, an image of a type
/// providers refuse is a note, and a tool result keeps its pairing with its call but never
/// sends blank text.
fn sendable_block(block: &ContentBlock) -> Option<ContentBlock> {
    match block {
        ContentBlock::Media {
            mime_type,
            alt_text,
            ..
        } if !SENDABLE_IMAGE_TYPES.contains(&mime_type.as_str()) => Some(media_note(
            mime_type,
            alt_text.as_deref(),
            "providers do not take this type",
        )),
        ContentBlock::Text { text, .. } | ContentBlock::CompactionSummary { text, .. }
            if is_blank(text) =>
        {
            None
        }
        ContentBlock::ToolUse { id, name, input } if !input.is_object() => {
            Some(ContentBlock::tool_use(
                id,
                name,
                match input {
                    Value::Null => serde_json::json!({}),
                    other => serde_json::json!({ "value": other }),
                },
            ))
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            cache_control,
            media,
        } => Some(ContentBlock::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: if is_blank(content) {
                EMPTY_TOOL_RESULT.to_string()
            } else {
                content.clone()
            },
            is_error: *is_error,
            cache_control: cache_control.clone(),
            media: media.iter().filter_map(sendable_block).collect(),
        }),
        other => Some(other.clone()),
    }
}

/// `id` as every provider accepts a tool call id (`[A-Za-z0-9_-]+`), made unique in `seen`:
/// some providers reuse ids such as `call_0` from one step to the next.
fn sendable_id(id: &str, seen: &mut HashSet<String>) -> String {
    let base: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = if base.is_empty() {
        "call".to_string()
    } else {
        base
    };
    let mut sent = base.clone();
    for n in 2.. {
        if seen.insert(sent.clone()) {
            break;
        }
        sent = format!("{base}_{n}");
    }
    sent
}

/// `messages` as every provider accepts them, whatever history stored. No blank text block
/// (Anthropic answers one with HTTP 400 "text content blocks must contain non-whitespace
/// text"), no message left with nothing in it and no message marked [`Message::removed`].
/// Every tool call is answered by the next user message, results first, under an id unique in
/// the request: a call that never got a result gets [`UNANSWERED_TOOL_CALL`], and a result
/// whose call is gone is sent as plain text. Thinking is kept only after the latest user
/// message that is more than tool results: its signature is checked by the provider and model
/// that made it, and a provider needs it only to continue a tool loop. Each wire builder sends
/// only this.
pub fn sendable_messages(messages: &[Message]) -> Vec<Message> {
    sendable_with_sources(messages)
        .into_iter()
        .map(|(_, m)| m)
        .collect()
}

/// [`sendable_messages`], each with the index in `messages` it was sent for: `None` for a
/// message added to answer calls left without results. A provider's `messages.N` names the
/// `N`th of these.
pub fn sendable_with_sources(messages: &[Message]) -> Vec<(Option<usize>, Message)> {
    let turn_start = messages.iter().rposition(|m| {
        m.role == Role::User
            && m.removed.is_none()
            && (m.content.iter()).any(|b| !matches!(b, ContentBlock::ToolResult { .. }))
    });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    // The latest assistant message's calls still waiting for results: (stored id, sent id).
    let mut waiting: Vec<(String, String)> = Vec::new();
    let unanswered = |waiting: &mut Vec<(String, String)>| -> (Option<usize>, Message) {
        let results = waiting
            .drain(..)
            .map(|(_, sent)| ContentBlock::tool_result(sent, UNANSWERED_TOOL_CALL, true))
            .collect();
        (None, Message::user(results))
    };
    for (i, m) in messages.iter().enumerate() {
        if m.removed.is_some() {
            continue;
        }
        let earlier_turn = turn_start.is_some_and(|t| i < t);
        let mut content: Vec<ContentBlock> = (m.content.iter())
            .filter(|b| !(earlier_turn && b.is_thinking()))
            .filter_map(sendable_block)
            .collect();
        match m.role {
            Role::Assistant => {
                if !waiting.is_empty() {
                    out.push(unanswered(&mut waiting));
                }
                for block in &mut content {
                    if let ContentBlock::ToolUse { id, .. } = block {
                        let sent = sendable_id(id, &mut seen);
                        waiting.push((std::mem::replace(id, sent.clone()), sent));
                    }
                }
            }
            Role::User => {
                let (mut results, mut rest) = (Vec::new(), Vec::new());
                for mut block in content {
                    let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } = &mut block
                    else {
                        rest.push(block);
                        continue;
                    };
                    match waiting.iter().position(|(stored, _)| stored == tool_use_id) {
                        Some(i) => {
                            *tool_use_id = waiting.remove(i).1;
                            results.push(block);
                        }
                        None => rest.push(ContentBlock::text(std::mem::take(content))),
                    }
                }
                if !waiting.is_empty() {
                    results.extend(unanswered(&mut waiting).1.content);
                }
                results.append(&mut rest);
                content = results;
            }
        }
        if !content.is_empty() {
            out.push((
                Some(i),
                Message {
                    role: m.role,
                    content,
                    id: m.id.clone(),
                    proactive_outbound: m.proactive_outbound,
                    removed: None,
                },
            ));
        }
    }
    if !waiting.is_empty() {
        out.push(unanswered(&mut waiting));
    }
    out
}

/// Where in the request a provider's error points, such as `messages.12.content.0`.
pub fn request_pointer(detail: &str) -> Option<&str> {
    let start = detail.find("messages.")?;
    let rest = &detail[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_'))
        .unwrap_or(rest.len());
    Some(rest[..end].trim_end_matches('.')).filter(|p| p.len() > "messages.".len())
}

/// The sent message a provider's error points at: `N` of `messages.N`.
pub fn pointed_message(detail: &str) -> Option<usize> {
    request_pointer(detail)?.split('.').nth(1)?.parse().ok()
}

const STORED_ITEM: &str = "[stored history item ";

/// `detail` saying that the message the provider pointed at is item `index` of the stored
/// history, as the daemon writes it on a refusal so a recovery can name the item.
pub fn with_stored_item(detail: &str, index: usize) -> String {
    format!("{STORED_ITEM}{index}] {detail}")
}

/// The stored history item a refusal's `detail` names (see [`with_stored_item`]).
pub fn stored_item(detail: &str) -> Option<usize> {
    let rest = &detail[detail.find(STORED_ITEM)? + STORED_ITEM.len()..];
    rest[..rest.find(']')?].parse().ok()
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The reply an agent gives to stay silent, for a message that needs no answer (a terminal
/// "👍" or "thanks"). It is never sent, and history stores a silent turn as this text.
pub const SILENT_REPLY: &str = "NO_REPLY";

/// True when `text` is no answer at all: empty, whitespace, or [`SILENT_REPLY`] in any case,
/// alone or followed by punctuation or more words ("NO_REPLY.", "NO_REPLY needed"). A word
/// that only begins with it ("NO_REPLYING") is an answer.
pub fn is_silent_reply(text: &str) -> bool {
    let t = text.trim();
    let n = SILENT_REPLY.len();
    t.is_empty()
        || (t
            .get(..n)
            .is_some_and(|head| head.eq_ignore_ascii_case(SILENT_REPLY))
            && !t[n..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// True while streamed `text` could still turn out silent (see [`is_silent_reply`]), so a
/// streaming sense holds it back instead of showing the sentinel as it is typed.
pub fn may_become_silent(text: &str) -> bool {
    let t = text.trim();
    is_silent_reply(t)
        || SILENT_REPLY
            .get(..t.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(t))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    /// Optional durable internal step identifier stamped on assistant messages so suspended
    /// approval checkpoints bind to their exact originating assistant message across mid-turn
    /// prefix compaction that shifts absolute array indices. Never sent on provider wires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Internal non-wire provenance flag marking assistant messages injected out-of-band by
    /// proactive outbound delivery recording (`outbound_record`). Never sent on provider wires,
    /// and never treated by approval recovery as a completed turn assistant reply.
    #[serde(default, skip_serializing_if = "is_false")]
    pub proactive_outbound: bool,
    /// Why this message was taken out of the conversation, when it was (`chat_history`): it
    /// stays in history, as it was, and is never sent to a provider again. Clearing it puts the
    /// message back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<String>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::text(text)],
            id: None,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::text(text)],
            id: None,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            id: None,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn user(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            id: None,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_proactive_outbound(mut self) -> Self {
        self.proactive_outbound = true;
        self
    }

    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn tool_uses(&self) -> Vec<(&str, &str, &Value)> {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.as_str(), name.as_str(), input))
                }
                _ => None,
            })
            .collect()
    }

    pub fn has_tool_use(&self) -> bool {
        !self.tool_uses().is_empty()
    }
}

/// Deterministic tool ordering for stable Breakpoint-2 prompt caching: eager tools first,
/// then deferred tools, sorted alphabetically by name within each group.
pub fn sort_tool_descriptors(tools: &mut [ToolDescriptor]) {
    tools.sort_by(|a, b| (a.defer_loading, &a.name).cmp(&(b.defer_loading, &b.name)));
}

/// Applies a single rolling Breakpoint-3 `CacheControl::ephemeral()` checkpoint on the last
/// cacheable block (`Text` or `ToolResult`) before the trailing `volatile_suffix` messages,
/// clearing any stale marks. Mutates only the passed slice (callers clone stored history first).
pub fn apply_conversation_cache_checkpoint(
    messages: &mut [Message],
    volatile_suffix: usize,
) -> Option<(usize, usize)> {
    for block in messages.iter_mut().flat_map(|m| m.content.iter_mut()) {
        match block {
            ContentBlock::Text { cache_control, .. }
            | ContentBlock::ToolResult { cache_control, .. } => *cache_control = None,
            _ => {}
        }
    }
    let stable_len = messages.len().saturating_sub(volatile_suffix);
    for mi in (0..stable_len).rev() {
        for bi in (0..messages[mi].content.len()).rev() {
            match &mut messages[mi].content[bi] {
                ContentBlock::Text { cache_control, .. }
                | ContentBlock::ToolResult { cache_control, .. } => {
                    *cache_control = Some(CacheControl::ephemeral());
                    return Some((mi, bi));
                }
                _ => {}
            }
        }
    }
    None
}

/// Sensible byte-equivalent budget for an inline image (~1,600 tokens) so raw base64 payloads
/// do not falsely blow past compaction thresholds.
const ESTIMATED_MEDIA_BYTES: usize = 6_400;

fn estimate_block_bytes(b: &ContentBlock) -> usize {
    match b {
        ContentBlock::Text { text, .. } => text.len(),
        ContentBlock::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
        ContentBlock::ToolResult { content, media, .. } => {
            content.len() + media.iter().map(estimate_block_bytes).sum::<usize>()
        }
        ContentBlock::Thinking { thinking, .. } => thinking.len(),
        ContentBlock::RedactedThinking { data, .. } => data.len(),
        ContentBlock::Media {
            handle, alt_text, ..
        } => {
            let alt = alt_text.as_deref().map_or(0, str::len);
            if handle.starts_with("data:") {
                ESTIMATED_MEDIA_BYTES + alt
            } else {
                handle.len().min(ESTIMATED_MEDIA_BYTES) + 256 + alt
            }
        }
        ContentBlock::ToolReference { tool_name } => tool_name.len(),
        ContentBlock::CompactionSummary { text, .. } => text.len(),
    }
}

/// Rough token estimate (4 bytes per token) used for budgeting, never for billing.
pub fn estimate_tokens(messages: &[Message]) -> usize {
    let bytes: usize = messages
        .iter()
        .map(|m| m.content.iter().map(estimate_block_bytes).sum::<usize>())
        .sum();
    bytes.div_ceil(4)
}

/// What a tool does to the world; drives approval and trust gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    #[default]
    Read,
    Write,
    Consequential,
}

/// Ouro AX tool descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub effect: Effect,
    /// Consequential calls with `confirm` suspend for a digest-bound approval.
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub defer_loading: bool,
}

impl ToolDescriptor {
    pub fn new(name: impl Into<String>, description: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema: schema,
            effect: Effect::Read,
            confirm: false,
            defer_loading: false,
        }
    }

    pub fn with_effect(mut self, effect: Effect, confirm: bool) -> Self {
        self.effect = effect;
        self.confirm = confirm;
        self
    }

    pub fn deferred(mut self) -> Self {
        self.defer_loading = true;
        self
    }
}
