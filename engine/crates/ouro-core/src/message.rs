//! Provider-native message IR. Nothing here borrows an OpenAI chat-completion shape.

use crate::exec::Trust;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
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
    /// `input` is an object, or the text that had arrived of a call the output token limit cut:
    /// that call never runs, and [`cut_off_call`] is its result.
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        /// Journal provenance, independent of the search name a later turn allocates.
        #[serde(default, skip_serializing_if = "is_false")]
        tool_search: bool,
        #[serde(default)]
        is_error: bool,
        /// The call never ran. Unset, it may have: it was cut off, say, or its hook hid the result.
        #[serde(default, skip_serializing_if = "is_false")]
        not_run: bool,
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
    /// A stored block this version can't read (a newer type after a rollback, say): kept and
    /// saved back as it was, so the rest of the history still loads, and never sent.
    #[serde(untagged)]
    Unknown(Value),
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
            tool_search: false,
            is_error,
            not_run: false,
            cache_control: None,
            media: Vec::new(),
        }
    }

    /// The result of a call that never ran, and why.
    pub fn not_run(id: impl Into<String>, why: impl Into<String>) -> Self {
        let mut result = Self::tool_result(id, why, true);
        if let Self::ToolResult { not_run, .. } = &mut result {
            *not_run = true;
        }
        result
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
            tool_search: false,
            is_error,
            not_run: false,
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

/// The last words of a text that was cut, enough to go on from.
pub(crate) fn tail(text: &str) -> String {
    let skipped = text.chars().count().saturating_sub(60);
    text.chars().skip(skipped).collect()
}

/// What the agent is told about a call the output token limit cut, or `None` for a whole call.
///
/// A provider may hold each argument back until it is complete, as Claude's API does, so one cut
/// inside a long file can arrive with none of it. What arrived then says nothing about how much was
/// written, and half its size is no advice.
pub fn cut_off_call(input: &Value) -> Option<String> {
    let got = input.as_str()?;
    let end = tail(got);
    let (arrived, size) = if got.trim().trim_start_matches('{').trim().is_empty() {
        (
            "None of them arrived, so how much you had written isn't known.".to_string(),
            "smaller parts",
        )
    } else if ends_inside_a_value(got) {
        (
            format!(
                "They were cut at {} characters, ending `{end}`.",
                got.chars().count()
            ),
            "parts of half that size or less",
        )
    } else {
        (
            format!(
                "What arrived ends `{end}`, before the next value, so how much you had written isn't known."
            ),
            "smaller parts",
        )
    };
    Some(format!(
        "not run: your step reached its output token limit, or filled the model's context window, before this call's arguments were complete, so nothing was run or changed. {arrived} Send it again in {size}, one part per step: for a long file, write only its start now, then add each next part with append_file. Thinking, text and every call in a step share the one limit."
    ))
}

/// Whether cut arguments stop inside a string or a list's number. Then they came as they were
/// written, and what arrived is how much that was. Anywhere else, a value may have been held back.
fn ends_inside_a_value(json: &str) -> bool {
    let (mut in_string, mut escaped, mut open) = (false, false, Vec::new());
    for c in json.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '{' | '[' if !in_string => open.push(c),
            '}' | ']' if !in_string => {
                open.pop();
            }
            _ => {}
        }
    }
    in_string || (open.last() == Some(&'[') && json.ends_with(|c: char| c.is_ascii_digit()))
}

/// What a provider is sent as the result of a stored tool call that never got one (a call
/// left waiting on an approval when the person moved on, say): providers refuse a call
/// without its result.
pub const UNANSWERED_TOOL_CALL: &str = "(no result: this call was never answered)";

/// Where a media handle's bytes come from, once it is a base64 `data:` URL or an http(s) URL.
pub enum MediaSource<'a> {
    Base64 { mime: &'a str, data: &'a str },
    Url(&'a str),
}

/// `handle` as a provider can be sent it, or `None` when it is neither a base64 `data:` URL
/// nor an http(s) URL (an unresolved `media-123` or `session-media:` handle, say).
pub fn media_source<'a>(handle: &'a str, mime_type: &'a str) -> Option<MediaSource<'a>> {
    if handle.starts_with("https://") || handle.starts_with("http://") {
        return Some(MediaSource::Url(handle));
    }
    let (mime, data) = handle
        .strip_prefix("data:")?
        .split_once(',')
        .and_then(|(meta, data)| meta.strip_suffix(";base64").map(|m| (m, data)))
        .filter(|(_, data)| !data.is_empty())?;
    let mime = if mime.is_empty() { mime_type } else { mime };
    Some(MediaSource::Base64 { mime, data })
}

/// What a provider is sent in place of an image or file it can't be sent, so the turn runs.
pub fn media_note(mime_type: &str, alt_text: Option<&str>, reason: &str) -> ContentBlock {
    ContentBlock::text(match alt_text.map(str::trim).filter(|a| !a.is_empty()) {
        Some(alt) => format!("[{mime_type} left out, {reason}: {alt}]"),
        None => format!("[{mime_type} left out, {reason}]"),
    })
}

/// Anthropic's limits for one image, the strictest of the engine's providers
/// (<https://platform.claude.com/docs/en/build-with-claude/vision#request-limits>): 10 MB
/// base64-encoded, 8000x8000 px, and 3000 px a side on every platform once a request carries
/// more than 20 images. Anthropic refuses the whole request when one image breaks them.
const MAX_IMAGE_BASE64_BYTES: usize = 10_000_000;
pub const MAX_IMAGE_PX: u32 = 8000;
const MANY_IMAGES: usize = 20;
const MAX_IMAGE_PX_MANY: u32 = 3000;
/// How much of an image's base64 is read for its size: enough to pass a JPEG's metadata.
const IMAGE_HEADER_BASE64: usize = 256 * 1024 / 3 * 4;

/// `(width, height)` read from a PNG, GIF, WebP or JPEG header, or `None` for anything else.
fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let at = |i: usize, n: usize| b.get(i..i + n);
    let be = |i, n| Some(at(i, n)?.iter().fold(0u32, |v, &x| v << 8 | u32::from(x)));
    let le = |i, n| {
        Some(
            at(i, n)?
                .iter()
                .rev()
                .fold(0u32, |v, &x| v << 8 | u32::from(x)),
        )
    };
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be(16, 4)?, be(20, 4)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le(6, 2)?, le(8, 2)?));
    }
    if b.starts_with(b"RIFF") && at(8, 4) == Some(b"WEBP") {
        return match at(12, 4)? {
            b"VP8X" => Some((le(24, 3)? + 1, le(27, 3)? + 1)),
            b"VP8 " => Some((le(26, 2)? & 0x3fff, le(28, 2)? & 0x3fff)),
            b"VP8L" => le(21, 4).map(|v| ((v & 0x3fff) + 1, (v >> 14 & 0x3fff) + 1)),
            _ => None,
        };
    }
    if !b.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut i = 2;
    loop {
        let &[0xff, marker] = at(i, 2)? else {
            return None;
        };
        match marker {
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                return Some((be(i + 7, 2)?, be(i + 5, 2)?));
            }
            0xff => i += 1,
            0x01 | 0xd0..=0xd7 => i += 2,
            _ => i += 2 + be(i + 2, 2)? as usize,
        }
    }
}

/// The image types every provider takes; Anthropic and OpenAI refuse others (HEIC, say).
const SENDABLE_IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Why an image can't be sent as it is (its handle can't be loaded, its type isn't one every
/// provider takes, or it breaks a provider's size limit), or `None` when it can. A base64
/// image is read for its pixel size.
fn unsendable_media(handle: &str, mime_type: &str, max_px: u32) -> Option<String> {
    use base64::Engine as _;
    let Some(source) = media_source(handle, mime_type) else {
        return Some("its handle can't be loaded".into());
    };
    let mime = match source {
        MediaSource::Base64 { mime, .. } => mime,
        MediaSource::Url(_) => mime_type,
    };
    if !SENDABLE_IMAGE_TYPES.contains(&mime) {
        return Some("providers take only JPEG, PNG, GIF and WebP".into());
    }
    let MediaSource::Base64 { data, .. } = source else {
        return None;
    };
    if data.len() > MAX_IMAGE_BASE64_BYTES {
        return Some(format!(
            "it is over the {MAX_IMAGE_BASE64_BYTES} bytes of base64 a provider takes"
        ));
    }
    let head = data.get(..IMAGE_HEADER_BASE64).unwrap_or(data);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(head)
        .ok()?;
    let (w, h) = image_size(&bytes)?;
    (w.max(h) > max_px).then(|| format!("{w}x{h} px is over the {max_px} px a provider takes"))
}

/// The block as a provider may be sent it, or `None` when there is nothing to send: blank text,
/// blank summaries and blocks this version can't read go, an image a provider would refuse is a
/// short note, a tool call's input is always a JSON object, and a tool result keeps its pairing
/// with its call but never sends blank text. No image may be wider or taller than `max_px`.
fn sendable_block(block: &ContentBlock, max_px: u32) -> Option<ContentBlock> {
    match block {
        ContentBlock::Text { text, .. } | ContentBlock::CompactionSummary { text, .. }
            if is_blank(text) =>
        {
            None
        }
        ContentBlock::Unknown(_) => None,
        ContentBlock::Media {
            handle,
            mime_type,
            alt_text,
        } => Some(match unsendable_media(handle, mime_type, max_px) {
            Some(reason) => media_note(mime_type, alt_text.as_deref(), &reason),
            None => block.clone(),
        }),
        ContentBlock::ToolUse { id, name, input } if !input.is_object() => {
            Some(ContentBlock::tool_use(
                id,
                name,
                match input {
                    Value::Null | Value::String(_) => serde_json::json!({}),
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
            ..
        } => Some(ContentBlock::ToolResult {
            tool_use_id: tool_use_id.clone(),
            tool_search: false,
            not_run: false,
            content: if is_blank(content) {
                EMPTY_TOOL_RESULT.to_string()
            } else {
                content.clone()
            },
            is_error: *is_error,
            cache_control: cache_control.clone(),
            media: media
                .iter()
                .filter_map(|m| sendable_block(m, max_px))
                .collect(),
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

/// Results are recorded in execution order, including skipped calls. This is
/// also the pairing order when a provider reuses an id within one batch.
fn rest_last<T>(calls: &mut [T], name: impl Fn(&T) -> &str) {
    calls.sort_by_key(|call| name(call) == "rest");
}

/// `messages` as every provider accepts them, whatever history stored. No blank text block
/// (Anthropic answers one with HTTP 400 "text content blocks must contain non-whitespace
/// text"), no message left with nothing in it and no message marked [`Message::removed`].
/// Every tool call is answered by the next user message, results first, under an id unique in
/// the request: a call that never got a result gets [`UNANSWERED_TOOL_CALL`], and a result
/// whose call is gone is sent as plain text. An image that can't be loaded or that breaks a
/// provider's limits goes as a short note. Each wire builder sends only this.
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
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    // The latest assistant message's calls still waiting for results: (stored id, sent id, what
    // to answer without one).
    type Waiting = Vec<(String, String, String)>;
    let mut waiting = Waiting::new();
    let unanswered = |waiting: &mut Waiting| -> (Option<usize>, Message) {
        let results = waiting
            .drain(..)
            .map(|(_, sent, why)| ContentBlock::tool_result(sent, why, true))
            .collect();
        (None, Message::user(results))
    };
    let images = messages
        .iter()
        .filter(|m| m.removed.is_none())
        .flat_map(Message::media_handles)
        .count();
    let max_px = if images > MANY_IMAGES {
        MAX_IMAGE_PX_MANY
    } else {
        MAX_IMAGE_PX
    };
    for (i, m) in messages.iter().enumerate() {
        if m.removed.is_some() {
            continue;
        }
        let mut content: Vec<ContentBlock> = (m.content.iter())
            .filter_map(|b| sendable_block(b, max_px))
            .collect();
        match m.role {
            Role::Assistant => {
                if !crate::turn::is_proactive_outbound_message(m) {
                    keep_only_said(&mut content, false);
                }
                if !waiting.is_empty() {
                    out.push(unanswered(&mut waiting));
                }
                let mut calls: Vec<_> = content
                    .iter_mut()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, .. } => Some(id),
                        _ => None,
                    })
                    .zip(m.tool_uses())
                    .collect();
                rest_last(&mut calls, |(_, (_, name, _))| name);
                for (id, (_, _, input)) in calls {
                    let why = cut_off_call(input).unwrap_or_else(|| UNANSWERED_TOOL_CALL.into());
                    let sent = sendable_id(id, &mut seen);
                    waiting.push((std::mem::replace(id, sent.clone()), sent, why));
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
                    match waiting
                        .iter()
                        .position(|(stored, ..)| stored == tool_use_id)
                    {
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
                    read_notes: Vec::new(),
                    group_all_family: None,
                    pending_trim: None,
                    turn_clock: None,
                    wait: None,
                    stand_in: None,
                    shown: false,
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

/// `detail` saying that the message the provider pointed at is item `number` of the stored
/// history, counted as the `chat_history` tool counts, as the daemon writes it on a refusal so
/// a recovery can name the item.
pub fn with_stored_item(detail: &str, number: usize) -> String {
    format!("{STORED_ITEM}{number}] {detail}")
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
/// "👍" or "thanks"). It is never sent. Hosts with the `rest` tool record a call and result.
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

/// `content`'s text blocks, joined.
pub(crate) fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// How a delivered send's record begins in history. Only the send path writes it
/// (`outbound_record`); in the agent's own text it is a look-alike.
const SEND_MARKER: &str = "[you sent this";

/// Leaves only what the agent said in its own `content`. A silent reply is just
/// [`SILENT_REPLY`] (nothing, beside tool calls), whatever was written after it, unless the text
/// `continues` a cut-off reply. A look-alike of the send marker, in any letter case, is made to
/// say that it is no send record.
pub(crate) fn keep_only_said(content: &mut Vec<ContentBlock>, continues: bool) {
    let whole = text_of(content);
    if !continues && !whole.trim().is_empty() && is_silent_reply(&whole) {
        let mut said = (content.iter()).any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        content.retain_mut(|b| match b {
            // The kept block is changed in place, so a cache breakpoint on it stays.
            ContentBlock::Text { text, .. } => {
                *text = SILENT_REPLY.to_string();
                !std::mem::replace(&mut said, true)
            }
            _ => true,
        });
        return;
    }
    for block in content {
        if let ContentBlock::Text { text, .. } = block {
            // ASCII lowercasing keeps every byte offset. Last first, so earlier ones hold.
            let lower = text.to_ascii_lowercase();
            for (i, _) in lower.rmatch_indices(SEND_MARKER) {
                text.insert_str(i + 1, "not a send record: ");
            }
        }
    }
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

/// A cut checkpointed before the model answered. Its dates belong to the original viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTrim {
    pub times: Option<(u64, u64)>,
    pub trust: crate::Trust,
}

/// The last clock shown in a conversation turn, including whose time to show after approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnClock {
    pub shown_ms: u64,
    pub friend_id: Option<String>,
    /// Identifies a resumed step even when trimming drops the call that opened it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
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
    /// Internal note IDs checkpointed with this turn's opening, never sent to a provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_notes: Vec<String>,
    /// The audience verified at a group turn's opening, for approval resume across restarts.
    /// Absent on direct chats and older messages. Never sent to a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_all_family: Option<bool>,
    /// Saved with a turn that failed, for the next one to tell. Never sent on provider wires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_trim: Option<PendingTrim>,
    /// Checkpointed with a clock reading, never sent to a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_clock: Option<TurnClock>,
    /// How long the person this turn answers had waited as of this step, never sent to a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<crate::waiting::Wait>,
    /// Who wrote this step in place of the turn's own model, so that one goes on with the turn after
    /// an approval or a restart. Never sent to a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<Box<crate::exec::ModelFallback>>,
    /// Whether the person the turn answers saw its text as it was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown: bool,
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
            read_notes: Vec::new(),
            group_all_family: None,
            pending_trim: None,
            turn_clock: None,
            wait: None,
            stand_in: None,
            shown: false,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::text(text)],
            id: None,
            read_notes: Vec::new(),
            group_all_family: None,
            pending_trim: None,
            turn_clock: None,
            wait: None,
            stand_in: None,
            shown: false,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            id: None,
            read_notes: Vec::new(),
            group_all_family: None,
            pending_trim: None,
            turn_clock: None,
            wait: None,
            stand_in: None,
            shown: false,
            proactive_outbound: false,
            removed: None,
        }
    }

    pub fn user(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            id: None,
            read_notes: Vec::new(),
            group_all_family: None,
            pending_trim: None,
            turn_clock: None,
            wait: None,
            stand_in: None,
            shown: false,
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
        text_of(&self.content)
    }

    /// The handle of every image or file in the message, those a tool returned included.
    pub fn media_handles(&self) -> impl Iterator<Item = &str> {
        self.content
            .iter()
            .flat_map(|b| match b {
                ContentBlock::ToolResult { media, .. } => media.as_slice(),
                other => std::slice::from_ref(other),
            })
            .filter_map(|b| match b {
                ContentBlock::Media { handle, .. } => Some(handle.as_str()),
                _ => None,
            })
    }

    /// [`Self::media_handles`] without those a request always leaves out, however few images it
    /// has. A handle that isn't loaded yet counts.
    pub(crate) fn sendable_pictures(&self) -> impl Iterator<Item = &str> {
        self.content
            .iter()
            .flat_map(|b| match b {
                ContentBlock::ToolResult { media, .. } => media.as_slice(),
                other => std::slice::from_ref(other),
            })
            .filter_map(|b| match b {
                ContentBlock::Media {
                    handle, mime_type, ..
                } if media_source(handle, mime_type).is_none()
                    || unsendable_media(handle, mime_type, MAX_IMAGE_PX).is_none() =>
                {
                    Some(handle.as_str())
                }
                _ => None,
            })
    }

    /// The blocks a message's images and files can be in: its own and those a tool returned.
    pub fn media_blocks_mut(&mut self) -> impl Iterator<Item = &mut ContentBlock> {
        self.content.iter_mut().flat_map(|b| match b {
            ContentBlock::ToolResult { media, .. } => media.as_mut_slice(),
            other => std::slice::from_mut(other),
        })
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

    /// The calls in the order their results are recorded, not necessarily the order shown.
    pub fn tool_uses_in_execution_order(&self) -> Vec<(&str, &str, &Value)> {
        let mut calls = self.tool_uses();
        rest_last(&mut calls, |(_, name, _)| name);
        calls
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
pub(crate) const ESTIMATED_MEDIA_BYTES: usize = 6_400;

pub(crate) fn estimate_block_bytes(b: &ContentBlock) -> usize {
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
        ContentBlock::Unknown(value) => value.to_string().len(),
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

/// Which calls need Family trust. A conditional tool is still usable without
/// the named arguments; its executor checks the actual input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FamilyRequirement {
    #[default]
    None,
    Always,
    Arguments(std::collections::BTreeSet<String>),
}

/// Ouro AX tool descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    /// The catalog search, even if an installed tool already owns `find_tools`.
    #[serde(skip)]
    pub is_tool_search: bool,
    /// Unshortened server and local name for comparing MCP tools before wire encoding.
    #[serde(skip)]
    pub mcp_origin: Option<(String, String)>,
    #[serde(skip)]
    pub family_requirement: FamilyRequirement,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub effect: Effect,
    /// Consequential calls with `confirm` suspend for a digest-bound approval.
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub defer_loading: bool,
    /// The tool takes [`REPEATABLE`]: a call that says it is safe to run twice is finished
    /// when new guidance arrives, not skipped. A tool's own hint that it is idempotent does not
    /// count: a delete is idempotent, and "don't delete it" must still stop it.
    #[serde(default)]
    pub takes_repeatable: bool,
    /// Refuses a call from a guest's turn that nobody approved. A tool's name can say which services
    /// the owner uses, so [`crate::exec::offered_tools`] keeps it from the guests it would refuse.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuses_guests: bool,
    /// The least trust the tool lets a call through with. The tool still checks it; saying it here
    /// lets a refusal and an approval name it before the call runs. None is a tool that says
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Trust>,
    /// Arguments that need more, as JSON pointers: a call that passes one needs the trust beside it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_with: Vec<(String, Trust)>,
    /// What needs more once a call says what it opens, such as a private file, in words a refusal
    /// can use. Nothing reads it from the arguments, so it sets no approver.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_for: Vec<(String, Trust)>,
    /// It changes something and is still quick enough for the turn that talks with a person.
    #[serde(default)]
    pub in_chat: bool,
    /// Though it changes something, it says itself who below [`crate::Trust::Friend`] may call it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_trust: bool,
    /// Where its results' words come from, when nobody in the chat and not the agent wrote
    /// them: each result is marked with it, or with the exact place the result names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside: Option<String>,
    /// The tool only looks something up on the web. It is no [`Effect::Read`], because the
    /// request itself leaves the machine, so it needs Friend trust.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub looks_up_web: bool,
}

/// Keep installed tools at their original names, including on portable wires.
pub fn available_tool_name(base: &str, tools: &[ToolDescriptor]) -> String {
    let mut name = base.to_owned();
    let mut suffix = 2;
    while tools.iter().any(|tool| tool.name == name) {
        name = format!("{base}_{suffix}");
        suffix += 1;
    }
    name
}

/// The argument a call sets when running it twice does no harm.
pub const REPEATABLE: &str = "repeatable";

/// The argument in which a `send_message` call says how the message fits what people have said.
/// It is written for the agent's own sake: nobody receives it, and nothing checks it.
pub const AS_SAID: &str = "as_said";

/// The same for each file the call sends: what looks different in it, and what they'd ask about it.
pub const AS_SEEN: &str = "as_seen";

/// `input` as what the call does: a `send_message` without its [`AS_SAID`] and [`AS_SEEN`], which
/// are worded afresh each time, so the same message is still the same call.
pub fn deed<'a>(tool: &str, input: &'a Value) -> Cow<'a, Value> {
    if tool != "send_message" || !input.is_object() {
        return Cow::Borrowed(input);
    }
    let mut input = input.clone();
    let files = input.get_mut("attachments").and_then(Value::as_array_mut);
    for file in files.into_iter().flatten().filter_map(Value::as_object_mut) {
        file.remove(AS_SEEN);
    }
    input.as_object_mut().map(|args| args.remove(AS_SAID));
    Cow::Owned(input)
}

/// The argument that says most about a tool call: its path, command, query or URL, else its first
/// text, else all of them as JSON.
pub fn telling_arg(input: &Value) -> String {
    const TELLING: [&str; 11] = [
        "path",
        "file_path",
        "file",
        "command",
        "cmd",
        "query",
        "pattern",
        "url",
        "name",
        "id",
        "message",
    ];
    match input {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Object(map) => TELLING
            .iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str))
            .or_else(|| map.values().find_map(Value::as_str))
            .map_or_else(|| input.to_string(), str::to_string),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl ToolDescriptor {
    pub fn new(name: impl Into<String>, description: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            is_tool_search: false,
            mcp_origin: None,
            family_requirement: FamilyRequirement::None,
            description: description.into(),
            input_schema: schema,
            effect: Effect::Read,
            confirm: false,
            defer_loading: false,
            takes_repeatable: false,
            refuses_guests: false,
            needs: None,
            needs_with: Vec::new(),
            needs_for: Vec::new(),
            in_chat: false,
            checks_trust: false,
            outside: None,
            looks_up_web: false,
        }
    }

    /// Lets a call of this tool say it is [`REPEATABLE`].
    pub fn with_repeatable(mut self) -> Self {
        self.takes_repeatable = true;
        self
    }

    /// Says its results hold words `from` outside the chat (see [`crate::outside`]).
    pub fn with_outside(mut self, from: impl Into<String>) -> Self {
        self.outside = Some(from.into());
        self
    }

    /// Marks a tool that [looks things up on the web](Self::looks_up_web).
    pub fn for_web_lookup(mut self) -> Self {
        self.looks_up_web = true;
        self.with_effect(Effect::Write, false)
    }

    /// Whether a call with `input` waits for guidance that arrived before it ran.
    pub fn yields_to_guidance(&self, input: &Value) -> bool {
        self.effect == Effect::Consequential && self.yields_to_warning(input)
    }

    /// Whether a call with `input` waits for a warning ([`crate::CancelToken::steer_warning`])
    /// that arrived before it ran.
    pub fn yields_to_warning(&self, input: &Value) -> bool {
        self.effect != Effect::Read && !(self.takes_repeatable && input[REPEATABLE] == true)
    }

    /// Whether nothing may take back what a call did. An MCP server doesn't say whether what it
    /// changes can be changed back.
    pub fn cannot_undo(&self) -> bool {
        match self.effect {
            Effect::Read => false,
            Effect::Write => {
                self.mcp_origin.is_some() || ["send_message", "voice_call"].contains(&&*self.name)
            }
            Effect::Consequential => true,
        }
    }

    pub fn with_effect(mut self, effect: Effect, confirm: bool) -> Self {
        self.effect = effect;
        self.confirm = confirm;
        self
    }

    /// Whether a turn at `trust` is a stranger's and may not call this. Such a turn is given what it
    /// needs, so it reads nothing, of the agent or of anything else. It may still end in silence.
    pub fn refuses_strangers(&self, trust: crate::Trust) -> bool {
        trust == crate::Trust::Stranger && !self.checks_trust && self.name != "rest"
    }

    /// Whether a turn at `trust` could use this, or ask the owner to approve it. Every guest is
    /// shown the same tools, so that they share one cached prompt: one that only needs Friend
    /// trust stays in an acquaintance's list, and the call is refused.
    pub(crate) fn offered_to(&self, trust: Trust) -> bool {
        let below = self.needs > Some(trust.max(Trust::Friend)) && !self.checks_trust;
        let refused = below
            || (self.refuses_guests && trust.is_guest())
            || self.refuses_strangers(trust)
            || (trust < Trust::Family && self.family_requirement == FamilyRequirement::Always);
        let owner_can_approve =
            trust >= Trust::Friend && self.effect == Effect::Consequential && self.confirm;
        !refused || owner_can_approve
    }

    /// Whether a helper at `trust` gets this. Helpers share no cached prompt with other guests, so
    /// a tool a turn is only shown for the cache's sake is left out.
    pub(crate) fn held_by_helper(&self, trust: Trust) -> bool {
        let answers = trust >= Trust::Friend
            || self.checks_trust
            || (self.effect == Effect::Read && self.needs <= Some(trust));
        answers && self.offered_to(trust)
    }

    pub fn refusing_guests(mut self) -> Self {
        self.refuses_guests = true;
        self.needing(Trust::Own)
    }

    /// Says that every call needs at least `trust`.
    pub fn needing(mut self, trust: Trust) -> Self {
        self.needs = self.needs.max(Some(trust));
        self
    }

    /// Says that a call which passes the argument at `pointer` needs at least `trust`.
    pub fn needing_with(mut self, pointer: impl Into<String>, trust: Trust) -> Self {
        self.needs_with.push((pointer.into(), trust));
        self
    }

    /// Says that `what`, which no argument's presence shows, needs at least `trust`.
    pub fn needing_for(mut self, what: impl Into<String>, trust: Trust) -> Self {
        self.needs_for.push((what.into(), trust));
        self
    }

    /// The least trust a call with `input` needs, as far as the tool says, and the argument that
    /// asks for it when it isn't the tool itself.
    pub fn needed_trust(&self, input: &Value) -> (Option<Trust>, Option<String>) {
        let passed = |pointer: &str| input.pointer(pointer).is_some_and(|v| !v.is_null());
        self.needs_with
            .iter()
            .filter(|(pointer, trust)| Some(*trust) > self.needs && passed(pointer))
            .max_by_key(|(_, trust)| *trust)
            .map_or((self.needs, None), |(pointer, trust)| {
                let name = pointer.split('/').nth(1).unwrap_or_default();
                let name = name.replace("~1", "/").replace("~0", "~");
                (Some(*trust), Some(name))
            })
    }

    /// Lets the turn in a chat hold this tool though it changes something.
    pub fn in_chat(mut self) -> Self {
        self.in_chat = true;
        self
    }

    pub fn checking_trust(mut self) -> Self {
        self.checks_trust = true;
        self
    }

    pub fn deferred(mut self) -> Self {
        self.defer_loading = true;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::image_size;

    #[test]
    fn reads_the_pixel_size_of_each_image_format() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 0x1f, 0x41, 0, 0, 0, 10]);
        assert_eq!(image_size(&png), Some((8001, 10)));
        assert_eq!(image_size(b"GIF89a\x41\x1f\x0a\x00"), Some((8001, 10)));
        let webp = |chunk: &[u8], rest: &[u8]| [b"RIFF\0\0\0\0WEBP", chunk, rest].concat();
        let vp8x = webp(b"VP8X", b"\0\0\0\0\0\0\0\0\x40\x1f\0\x09\0\0");
        assert_eq!(image_size(&vp8x), Some((8001, 10)));
        let vp8 = webp(b"VP8 ", b"\0\0\0\0\0\0\0\x9d\x01\x2a\x41\x1f\x0a\x00");
        assert_eq!(image_size(&vp8), Some((8001, 10)));
        // VP8L packs width-1 and height-1 into 14 bits each.
        let v: u32 = 8000 | 9 << 14;
        let vp8l = webp(
            b"VP8L",
            &[&[0, 0, 0, 0, 0x2f][..], &v.to_le_bytes()].concat(),
        );
        assert_eq!(image_size(&vp8l), Some((8001, 10)));
        assert_eq!(image_size(&webp(b"ALPH", b"")), None);
        // A JPEG's size is in its first start-of-frame, after any metadata segments.
        let jpeg = [
            &b"\xff\xd8\xff\xe1\0\x04ab\xff\xff\xd0"[..],
            b"\xff\xc4\0\x02\xff\xc0\0\x11\x08\0\x0a\x1f\x41",
        ]
        .concat();
        assert_eq!(image_size(&jpeg), Some((8001, 10)));
        assert_eq!(image_size(b"\xff\xd8\x00"), None);
        assert_eq!(image_size(b"\xff\xd8\xff\xe1\0\xff"), None);
        assert_eq!(image_size(b"not an image"), None);
    }
}
