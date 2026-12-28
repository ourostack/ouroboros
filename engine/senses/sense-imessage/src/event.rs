//! BlueBubbles webhook payload normalization into Sense Protocol `InboundParams`.
//!
//! Filters `isFromMe` echoes, decodes iMessage tapbacks into `ContentBlock::Reaction`, preserves
//! threading metadata, and emits `(transport = "imessage", sender_external_id)` as evidence only.
//!
//! A tapback keeps what it reacted to in `transport_meta.reaction`: the canonical `name`, the raw
//! `emoji` of an emoji tapback, and the `target` message (`message_id`, plus `text` when the
//! webhook or Apple's summary of the tapback, such as `Loved “See you at 6”`, quotes it). Removing
//! a tapback is ignored, not read as a message. BlueBubbles names the six classic tapbacks
//! (`love`, `-love`) and sends any other code as a number or a decimal string (`"2006"`).
//!
//! An inline reply names its thread's first message in `transport_meta.reply_to.message_id`, the
//! cross-transport shape the sense host reads to tell the model what is being replied to. That is
//! all iMessage reports, whichever message in the thread the person answered. Only
//! `threadOriginatorGuid` marks an inline reply (as v1 did): BlueBubbles' `replyToGuid` is not
//! read, so an ordinary message is never taken for a reply. A sticker or other non-tapback
//! message attached to an earlier one (`associatedMessageGuid`) names that message the same way.
//!
//! An app message (Find My, Apple Cash, Photos, Polls, any iMessage app) is one line from its
//! archive (`crate::balloon`), never the placeholder character BlueBubbles sends as its text.
//!
//! An edit (`updated-message` with `dateEdited`) is a new turn keyed by the edit and marked
//! `transport_meta.edited`; an unsend starts no turn; every event that is not a message (typing,
//! group renames, people joining or leaving) is ignored, never refused. `tests/corpus/` holds
//! real-world webhooks and what each must become.

use crate::TRANSPORT;
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentDescriptor {
    pub guid: String,
    pub mime: String,
    pub bytes: u64,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedEvent {
    Inbound {
        params: Box<InboundParams>,
        pending_attachments: Vec<AttachmentDescriptor>,
    },
    Ignored(&'static str),
}

/// Normalizes a BlueBubbles webhook JSON body into a [`ParsedEvent`].
pub fn parse_webhook_event(body: &Value, now_ms: u64) -> Result<ParsedEvent, String> {
    let event_type = body
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    match event_type {
        "new-message" | "updated-message" => {}
        // Typing, read state, group renames and people joining or leaving: nothing to answer.
        // Refusing them would only make BlueBubbles log a 400 for every group change.
        _ => return Ok(ParsedEvent::Ignored("non_message_event")),
    }
    let data = body
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "webhook missing `data` object".to_string())?;
    if data.get("isFromMe").and_then(Value::as_bool) == Some(true) {
        return Ok(ParsedEvent::Ignored("from_me_echo"));
    }
    // An unsend takes words back and adds none, so it starts no turn.
    if data.get("dateRetracted").and_then(Value::as_u64).is_some() {
        return Ok(ParsedEvent::Ignored("unsent"));
    }
    // An edit comes as the same message again with `dateEdited`: a new turn, keyed by the edit,
    // so it is not taken for a read or delivered echo of the original.
    let edited_at = (event_type == "updated-message")
        .then(|| data.get("dateEdited").and_then(Value::as_u64))
        .flatten();
    let guid = data
        .get("guid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "message missing `guid`".to_string())?;
    let chat_guid =
        extract_chat_guid(data).ok_or_else(|| "message missing chat guid".to_string())?;
    let sender =
        extract_sender_handle(data).ok_or_else(|| "message missing sender handle".to_string())?;
    let sent_at = data
        .get("dateCreated")
        .and_then(Value::as_u64)
        .unwrap_or(now_ms);
    let thread_id = data
        .get("threadOriginatorGuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != guid)
        .map(str::to_string);

    let chat = data
        .get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let people = chat
        .and_then(|c| c.get("participants"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let is_group = chat_guid.contains(";+;") || people.len() > 1;
    // The top-level destination can differ from chats[0]. Only a matching event
    // supplies evidence for the board, before dropping any unreadable addresses.
    let participant_count = chat
        .and_then(|c| c["guid"].as_str())
        .filter(|id| id.trim() == chat_guid)
        .map(|_| people.len());
    let participants: Vec<_> = people
        .iter()
        .filter_map(|p| p.get("address").and_then(Value::as_str))
        .map(normalize_handle)
        .filter(|s| !s.is_empty())
        .collect();

    // Check if this event is an iMessage tapback reaction.
    if let Some(tapback) = data.get("associatedMessageType").and_then(decode_tapback) {
        let summary = data.get("text").and_then(Value::as_str).unwrap_or("");
        let (name, emoji) = match tapback {
            Tapback::Removed => return Ok(ParsedEvent::Ignored("removed_tapback")),
            Tapback::Classic(name) => (name.to_string(), None),
            Tapback::Emoji => {
                let emoji = data
                    .get("associatedMessageEmoji")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_string)
                    .or_else(|| summary_emoji(summary));
                let name = emoji
                    .as_deref()
                    .map_or_else(|| "emoji".to_string(), canonical_emoji);
                (name, emoji)
            }
        };
        let target = data
            .get("associatedMessageGuid")
            .and_then(Value::as_str)
            .map(strip_part_prefix)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tapback missing associatedMessageGuid".to_string())?;
        let target_text = data
            .get("associatedMessageText")
            .and_then(Value::as_str)
            .and_then(snippet)
            .or_else(|| quoted_target(summary).and_then(snippet));
        let mut reaction = json!({ "name": name, "target": { "message_id": target } });
        if let Some(text) = target_text {
            reaction["target"]["text"] = json!(text);
        }
        if let Some(emoji) = emoji {
            reaction["emoji"] = json!(emoji);
        }
        return Ok(ParsedEvent::Inbound {
            params: Box::new(InboundParams {
                // BlueBubbles sends a message again as `updated-message` when it is read or
                // delivered; one key for both keeps that from recording the reaction twice.
                idempotency_key: format!("bb:reaction:{guid}"),
                transport: TRANSPORT.into(),
                conversation_id: chat_guid,
                thread_id,
                sender_external_id: sender,
                sent_at,
                content_blocks: vec![ContentBlock::Reaction {
                    target_external_id: target.into(),
                    name,
                }],
                attachments: vec![],
                transport_meta: json!({
                    "event_type": event_type,
                    "message_id": guid,
                    "is_group": is_group,
                    "participants": participants,
                    "participant_count": participant_count,
                    "reaction": reaction,
                }),
            }),
            pending_attachments: vec![],
        });
    }

    // An app message's text is only a placeholder; what its bubble shows is in its archive.
    let text: String = match crate::balloon::app_bundle(data) {
        Some(app) => crate::balloon::describe(app, data.get("payloadData")),
        None => data
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|c| !matches!(c, '\u{fffc}' | '\u{fffd}' | '\u{200b}' | '\u{feff}'))
            .collect::<String>()
            .trim()
            .to_string(),
    };
    let pending_attachments = extract_attachments(data);
    if text.is_empty() && pending_attachments.is_empty() {
        return Ok(ParsedEvent::Ignored("empty_message"));
    }

    let mut content_blocks = Vec::new();
    if !text.is_empty() {
        content_blocks.push(ContentBlock::Text { text });
    }
    let attachments: Vec<AttachmentRef> = pending_attachments
        .iter()
        .map(|a| AttachmentRef {
            handle: format!("attachment:imessage:{}", a.guid),
            mime: a.mime.clone(),
            bytes: a.bytes,
            name: a.name.clone(),
            path: None,
        })
        .collect();

    let mut transport_meta = json!({
        "event_type": event_type,
        "message_id": guid,
        "is_group": is_group,
        "participants": participants,
        "participant_count": participant_count,
    });
    if edited_at.is_some() {
        transport_meta["edited"] = json!(true);
    }
    let replied_to = thread_id.clone().or_else(|| {
        data.get("associatedMessageGuid")
            .and_then(Value::as_str)
            .map(strip_part_prefix)
            .filter(|s| !s.is_empty() && *s != guid)
            .map(str::to_string)
    });
    if let (Some(id), Some(meta)) = (replied_to, transport_meta.as_object_mut()) {
        meta.insert("reply_to".into(), json!({ "message_id": id }));
    }

    Ok(ParsedEvent::Inbound {
        params: Box::new(InboundParams {
            // One key for `new-message` and its read/delivered `updated-message` echoes, as for
            // tapbacks above, so an echo never starts a second turn.
            idempotency_key: edited_at.map_or_else(
                || format!("bb:msg:{guid}"),
                |at| format!("bb:edit:{guid}:{at}"),
            ),
            transport: TRANSPORT.into(),
            conversation_id: chat_guid,
            thread_id,
            sender_external_id: sender,
            sent_at,
            content_blocks,
            attachments,
            transport_meta,
        }),
        pending_attachments,
    })
}

/// Normalizes a phone/email handle: lowercases emails, strips spaces/formatting from phones.
pub fn normalize_handle(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('@') {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '+')
            .collect()
    }
}

/// Whether `raw` is an email address or phone number, which [`normalize_handle`] keeps whole. A
/// business has another kind (`urn:biz:...`, `BANK24`), whose digits would name somebody else.
pub(crate) fn is_address(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.contains('@') {
        return !raw.contains(':');
    }
    raw.contains(|c: char| c.is_ascii_digit())
        && (raw.chars()).all(|c| c.is_ascii_digit() || c.is_whitespace() || "+-().".contains(c))
}

fn extract_chat_guid(data: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(g) = data.get("chatGuid").and_then(Value::as_str)
        && !g.trim().is_empty()
    {
        return Some(g.trim().to_string());
    }
    data.get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("guid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_sender_handle(data: &serde_json::Map<String, Value>) -> Option<String> {
    let raw = data
        .get("handle")
        .and_then(|h| h.get("address"))
        .and_then(Value::as_str)
        .or_else(|| data.get("sender").and_then(Value::as_str))?;
    let norm = normalize_handle(raw);
    (!norm.is_empty()).then_some(norm)
}

fn extract_attachments(data: &serde_json::Map<String, Value>) -> Vec<AttachmentDescriptor> {
    data.get("attachments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let guid = a.get("guid").and_then(Value::as_str)?.trim().to_string();
                    if guid.is_empty() {
                        return None;
                    }
                    let mime = a
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_string();
                    let bytes = a.get("totalBytes").and_then(Value::as_u64).unwrap_or(0);
                    let name = a
                        .get("transferName")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    Some(AttachmentDescriptor {
                        guid,
                        mime,
                        bytes,
                        name,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn strip_part_prefix(guid: &str) -> &str {
    // BlueBubbles associatedMessageGuid often looks like "p:0/<guid>" or "bp:<guid>".
    if let Some((_, rest)) = guid.rsplit_once('/') {
        rest.trim()
    } else if let Some(rest) = guid.strip_prefix("bp:") {
        rest.trim()
    } else {
        guid.trim()
    }
}

/// What a message's `associatedMessageType` says about it as a tapback.
enum Tapback {
    /// One of the six classic tapbacks, by canonical name.
    Classic(&'static str),
    /// A tapback with any emoji (iOS 18), read from the message.
    Emoji,
    /// A tapback taken back.
    Removed,
}

/// Decodes an `associatedMessageType`: a code (`2000..=2005` classic, `2006` emoji, `3000` and
/// up removed) as a number or decimal string, or a BlueBubbles name (`love`, `-love`). `None` is
/// not a tapback: an ordinary message, or a sticker (`1000`, `2007`) read as one.
fn decode_tapback(val: &Value) -> Option<Tapback> {
    let code = val
        .as_i64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
    if let Some(code) = code {
        return match code {
            2000 => Some(Tapback::Classic("heart")),
            2001 => Some(Tapback::Classic("thumbs_up")),
            2002 => Some(Tapback::Classic("thumbs_down")),
            2003 => Some(Tapback::Classic("laugh")),
            2004 => Some(Tapback::Classic("emphasize")),
            2005 => Some(Tapback::Classic("question")),
            2006 => Some(Tapback::Emoji),
            3000..=3999 => Some(Tapback::Removed),
            _ => None,
        };
    }
    let raw = val.as_str()?.trim().to_ascii_lowercase();
    if let Some(rest) = raw.strip_prefix('-') {
        return (!rest.is_empty()).then_some(Tapback::Removed);
    }
    if let Some(canon) = ouro_chat_sense::reaction::from_platform(&raw) {
        return Some(Tapback::Classic(canon));
    }
    match raw.as_str() {
        "emphasize" => Some(Tapback::Classic("emphasize")),
        "question" => Some(Tapback::Classic("question")),
        "emoji" => Some(Tapback::Emoji),
        _ => None,
    }
}

/// The canonical name for a tapback emoji when there is one (`👍🏽` is `thumbs_up`), else the
/// emoji itself.
fn canonical_emoji(emoji: &str) -> String {
    let bare: String = emoji
        .chars()
        .filter(|c| !matches!(*c as u32, 0xFE0F | 0x1F3FB..=0x1F3FF))
        .collect();
    [emoji.to_string(), format!("{bare}\u{FE0F}"), bare]
        .iter()
        .find_map(|e| ouro_chat_sense::reaction::from_platform(e))
        .map_or_else(|| emoji.to_string(), str::to_string)
}

/// The emoji in Apple's summary of an emoji tapback (`Reacted 🎉 to “Shipped”`), outside the
/// quoted target, which may hold emoji of its own.
fn summary_emoji(summary: &str) -> Option<String> {
    let Some((at, open, close)) = quote_open(summary) else {
        return first_emoji(summary);
    };
    let after_open = at + open.len_utf8();
    let trail = summary[after_open..]
        .rfind(close)
        .map_or("", |end| &summary[after_open + end + close.len_utf8()..]);
    first_emoji(&summary[..at]).or_else(|| first_emoji(trail))
}

/// The first emoji in `text`, with any skin tone, keycap, flag half or joined parts.
fn first_emoji(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let start = (0..chars.len()).find(|&i| {
        is_emoji(chars[i])
            || (matches!(chars[i], '0'..='9' | '#' | '*')
                && chars.iter().skip(i + 1).take(2).any(|&k| k == '\u{20E3}'))
    })?;
    let mut end = start + 1;
    while let Some(&c) = chars.get(end) {
        let joined = chars[end - 1] == '\u{200D}' && is_emoji(c);
        let extends = matches!(
            c as u32,
            0xFE0F | 0x20E3 | 0x200D | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F
        );
        let flag_half = (0x1F1E6..=0x1F1FF).contains(&(c as u32))
            && (0x1F1E6..=0x1F1FF).contains(&(chars[start] as u32))
            && end == start + 1;
        if !(joined || extends || flag_half) {
            break;
        }
        end += 1;
    }
    Some(chars[start..end].iter().collect())
}

fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2300..=0x23FF | 0x2B00..=0x2BFF | 0x2190..=0x21FF
            | 0x3030 | 0x303D | 0x3297 | 0x3299 | 0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122
            | 0x2139 | 0x24C2 | 0x25AA..=0x25FE | 0x2934 | 0x2935
    )
}

/// Opening and closing quote marks Apple's tapback summaries use across languages.
const QUOTE_MARKS: [(char, char); 5] = [
    ('\u{201C}', '\u{201D}'),
    ('\u{201E}', '\u{201C}'),
    ('\u{00AB}', '\u{00BB}'),
    ('\u{300C}', '\u{300D}'),
    ('"', '"'),
];

/// The first opening quote mark in `summary`: where it is, and the pair it belongs to.
fn quote_open(summary: &str) -> Option<(usize, char, char)> {
    QUOTE_MARKS
        .iter()
        .filter_map(|&(open, close)| summary.find(open).map(|at| (at, open, close)))
        .min_by_key(|&(at, _, _)| at)
}

/// The reacted-to text Apple quotes in a tapback's summary (`Loved “See you at 6”`): from the
/// first opening quote mark to the last matching closing one.
fn quoted_target(summary: &str) -> Option<&str> {
    let (at, open, close) = quote_open(summary)?;
    let body = &summary[at + open.len_utf8()..];
    let end = body.rfind(close)?;
    Some(&body[..end])
}

/// Most characters of a quoted message kept, as the sense host quotes replies.
pub const SNIPPET_CHARS: usize = 240;

/// One line of at most [`SNIPPET_CHARS`] characters, cut with an ellipsis; `None` when there is
/// nothing to quote.
fn snippet(raw: &str) -> Option<String> {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= SNIPPET_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(SNIPPET_CHARS).collect();
    Some(format!("{}\u{2026}", cut.trim_end()))
}
