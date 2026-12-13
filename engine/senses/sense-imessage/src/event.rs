//! BlueBubbles webhook payload normalization into Sense Protocol `InboundParams`.
//!
//! Filters `isFromMe` echoes, decodes iMessage tapbacks into `ContentBlock::Reaction`, preserves
//! threading metadata, and emits `(transport = "imessage", sender_external_id)` as evidence only.
//!
//! An inline reply names the message it answers in `transport_meta.reply_to.message_id`, the
//! cross-transport shape the sense host reads to tell the model what is being replied to. Only
//! `threadOriginatorGuid` marks an inline reply (as v1 did): BlueBubbles' `replyToGuid` is not
//! read, so an ordinary message is never taken for a reply. A sticker or other non-tapback
//! message attached to an earlier one (`associatedMessageGuid`) names that message the same way.

use crate::TRANSPORT;
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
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
        "typing-indicator" | "chat-read-status-changed" | "message-send-error" => {
            return Ok(ParsedEvent::Ignored("non_message_event"));
        }
        other => return Err(format!("unsupported BlueBubbles event type `{other}`")),
    }
    let data = body
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "webhook missing `data` object".to_string())?;
    if data.get("isFromMe").and_then(Value::as_bool) == Some(true) {
        return Ok(ParsedEvent::Ignored("from_me_echo"));
    }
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

    let is_group = is_group_chat(data, &chat_guid);
    let participants = extract_participants(data);

    // Check if this event is an iMessage tapback reaction.
    if let Some(assoc_type) = data.get("associatedMessageType")
        && let Some((canonical, is_add)) = decode_tapback(assoc_type)
    {
        if !is_add {
            return Ok(ParsedEvent::Ignored("removed_tapback"));
        }
        let target = data
            .get("associatedMessageGuid")
            .and_then(Value::as_str)
            .map(strip_part_prefix)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tapback missing associatedMessageGuid".to_string())?;
        return Ok(ParsedEvent::Inbound {
            params: Box::new(InboundParams {
                idempotency_key: format!("bb:{event_type}:{guid}"),
                transport: TRANSPORT.into(),
                conversation_id: chat_guid,
                thread_id,
                sender_external_id: sender,
                sent_at,
                content_blocks: vec![ContentBlock::Reaction {
                    target_external_id: target.into(),
                    name: canonical.into(),
                }],
                attachments: vec![],
                transport_meta: json!({
                    "event_type": event_type,
                    "message_guid": guid,
                    "is_group": is_group,
                    "participants": participants,
                }),
            }),
            pending_attachments: vec![],
        });
    }

    let text: String = data
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !matches!(c, '\u{fffc}' | '\u{200b}' | '\u{feff}'))
        .collect::<String>()
        .trim()
        .to_string();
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
        "message_guid": guid,
        "is_group": is_group,
        "participants": participants,
    });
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
            idempotency_key: format!("bb:{event_type}:{guid}"),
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

fn is_group_chat(data: &serde_json::Map<String, Value>, chat_guid: &str) -> bool {
    if chat_guid.contains(";+;") {
        return true;
    }
    data.get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("participants"))
        .and_then(Value::as_array)
        .is_some_and(|p| p.len() > 1)
}

fn extract_participants(data: &serde_json::Map<String, Value>) -> Vec<String> {
    data.get("chats")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("participants"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("address").and_then(Value::as_str))
                .map(normalize_handle)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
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

/// Decodes iMessage numeric (`2000..=2005` add, `3000..=3005` remove) or string tapback codes
/// into `(canonical_reaction_name, is_add)`.
fn decode_tapback(val: &Value) -> Option<(&'static str, bool)> {
    if let Some(code) = val.as_i64() {
        return match code {
            2000 => Some(("heart", true)),
            2001 => Some(("thumbs_up", true)),
            2002 => Some(("thumbs_down", true)),
            2003 => Some(("laugh", true)),
            2004 => Some(("emphasize", true)),
            2005 => Some(("question", true)),
            3000..=3005 => Some(("removed", false)),
            _ => None,
        };
    }
    let raw = val.as_str()?.trim().to_ascii_lowercase();
    if let Some(rest) = raw.strip_prefix('-') {
        return (!rest.is_empty()).then_some(("removed", false));
    }
    if let Some(canon) = ouro_chat_sense::reaction::from_platform(&raw) {
        return Some((canon, true));
    }
    match raw.as_str() {
        "emphasize" => Some(("emphasize", true)),
        "question" => Some(("question", true)),
        _ => None,
    }
}
