//! Telegram `Update` normalization into Sense Protocol `InboundParams`.
//!
//! Handles `message`, `edited_message`, `message_reaction`, and `callback_query` (mapping signed
//! approval inline buttons directly to `ContentBlock::ApprovalAnswer`).

use crate::TRANSPORT;
use ouro_sense_sdk::{ContentBlock, Decision, InboundParams};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedUpdate {
    Inbound {
        update_id: u64,
        params: Box<InboundParams>,
        callback_query_id: Option<String>,
        /// The file it came with, still to be fetched. A Telegram message holds at most one.
        file: Option<IncomingFile>,
    },
    Ignored {
        update_id: u64,
        reason: &'static str,
    },
}

/// A file as a message names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncomingFile {
    /// What `getFile` takes.
    pub id: String,
    /// The same for the same file, whoever asks.
    pub unique_id: String,
    /// What a person would call it, for one without a name.
    pub what: &'static str,
    pub name: Option<String>,
    pub mime: Option<String>,
    pub bytes: Option<u64>,
}

/// Each field that can hold a message's file, and what to call it. An animation comes as a
/// document too, so it is looked for first.
const FILES: [(&str, &str); 8] = [
    ("photo", "photo"),
    ("animation", "animation"),
    ("voice", "voice note"),
    ("video_note", "video note"),
    ("video", "video"),
    ("audio", "audio"),
    ("sticker", "sticker"),
    ("document", "document"),
];

fn file_in(msg: &serde_json::Map<String, Value>) -> Option<IncomingFile> {
    FILES.iter().find_map(|(field, what)| {
        let sent = msg.get(*field)?;
        // A photo comes in several sizes.
        let file = match sent.as_array() {
            Some(sizes) => sizes.iter().max_by_key(|size| {
                let side = |of: &str| size[of].as_u64().unwrap_or(0);
                side("width").saturating_mul(side("height"))
            })?,
            None => sent,
        };
        let text = |of: &str| file[of].as_str().map(str::to_string);
        let id = text("file_id")?;
        let moving = file["is_animated"] == true;
        Some(IncomingFile {
            unique_id: text("file_unique_id").unwrap_or_default(),
            id,
            what,
            name: text("file_name").or_else(|| moving.then(|| "sticker.tgs".into())),
            mime: text("mime_type").or_else(|| moving.then(|| "application/x-tgsticker".into())),
            bytes: file["file_size"].as_u64(),
        })
    })
}

/// Encodes an approval button callback (`ouro:g:<req_id>:<digest>` or `ouro:d:<req_id>:<digest>`).
pub fn encode_approval_callback(decision: Decision, request_id: &str, digest: &str) -> String {
    let flag = match decision {
        Decision::Granted => "g",
        Decision::Denied => "d",
    };
    format!("ouro:{flag}:{request_id}:{digest}")
}

/// Decodes a callback payload into `(Decision, request_id, digest)` if it carries a valid approval.
pub fn decode_approval_callback(data: &str) -> Option<(Decision, String, String)> {
    let rest = data.strip_prefix("ouro:")?;
    let mut parts = rest.splitn(3, ':');
    let flag = parts.next()?;
    let req_id = parts.next()?.trim();
    let digest = parts.next()?.trim();
    if req_id.is_empty() || digest.is_empty() {
        return None;
    }
    let decision = match flag {
        "g" => Decision::Granted,
        "d" => Decision::Denied,
        _ => return None,
    };
    Some((decision, req_id.into(), digest.into()))
}

pub fn parse_update(update: &Value, now_ms: u64) -> Result<ParsedUpdate, String> {
    let update_id = update
        .get("update_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "telegram update missing `update_id`".to_string())?;

    if let Some(cq) = update.get("callback_query").and_then(Value::as_object) {
        return parse_callback_query(update_id, cq, now_ms);
    }
    if let Some(rx) = update.get("message_reaction").and_then(Value::as_object) {
        return parse_reaction(update_id, rx, now_ms);
    }
    if let Some(msg) = update
        .get("message")
        .or_else(|| update.get("edited_message"))
        .and_then(Value::as_object)
    {
        let edited = update.get("edited_message").is_some();
        return parse_message(update_id, msg, edited, now_ms);
    }
    Ok(ParsedUpdate::Ignored {
        update_id,
        reason: "unsupported_update_kind",
    })
}

fn parse_message(
    update_id: u64,
    msg: &serde_json::Map<String, Value>,
    edited: bool,
    now_ms: u64,
) -> Result<ParsedUpdate, String> {
    if msg
        .get("from")
        .and_then(|f| f.get("is_bot"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Ok(ParsedUpdate::Ignored {
            update_id,
            reason: "bot_message",
        });
    }
    let sender_id = msg
        .get("from")
        .and_then(|f| f.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram message missing from.id".to_string())?;
    let chat = msg
        .get("chat")
        .and_then(Value::as_object)
        .ok_or_else(|| "telegram message missing chat".to_string())?;
    let chat_id = chat
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram message missing chat.id".to_string())?;
    let chat_type = chat
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("private");
    let message_id = msg
        .get("message_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram message missing message_id".to_string())?;
    let file = file_in(msg);
    let mut text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty()
        && let Some(emoji) = msg.get("sticker").and_then(|s| s["emoji"].as_str())
    {
        text = format!("[sticker {emoji}]");
    }
    if text.is_empty() && file.is_none() {
        return Ok(ParsedUpdate::Ignored {
            update_id,
            reason: "empty_message",
        });
    }
    let sent_at = msg
        .get("date")
        .and_then(Value::as_u64)
        .map(|s| s.saturating_mul(1000))
        .unwrap_or(now_ms);
    // A forum topic is where the message lives; a reply only names the message it answers.
    // Telegram marks every message in a topic as a reply to the topic's first message.
    let thread_id = msg
        .get("message_thread_id")
        .and_then(Value::as_i64)
        .filter(|_| msg.get("is_topic_message").and_then(Value::as_bool) == Some(true));
    let replied_to = msg
        .get("reply_to_message")
        .and_then(|r| r.get("message_id"))
        .and_then(Value::as_i64)
        .filter(|id| Some(*id) != thread_id);

    let mut transport_meta = json!({
        "update_id": update_id,
        "message_id": message_id,
        "chat_type": chat_type,
        "edited": edited,
    });
    if let Some(id) = replied_to {
        transport_meta["reply_to"] = json!({ "message_id": id.to_string() });
    }
    let kind_tag = if edited { "edit" } else { "msg" };
    Ok(ParsedUpdate::Inbound {
        update_id,
        callback_query_id: None,
        file,
        params: Box::new(InboundParams {
            idempotency_key: format!("tg:{update_id}:{kind_tag}:{message_id}"),
            transport: TRANSPORT.into(),
            conversation_id: chat_id.to_string(),
            thread_id: thread_id.map(|id| id.to_string()),
            sender_external_id: sender_id.to_string(),
            sent_at,
            content_blocks: Some(text)
                .filter(|text| !text.is_empty())
                .map(|text| ContentBlock::Text { text })
                .into_iter()
                .collect(),
            attachments: vec![],
            transport_meta,
        }),
    })
}

fn parse_reaction(
    update_id: u64,
    rx: &serde_json::Map<String, Value>,
    now_ms: u64,
) -> Result<ParsedUpdate, String> {
    let sender_id = rx
        .get("user")
        .and_then(|u| u.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram reaction missing user.id".to_string())?;
    let chat_id = rx
        .get("chat")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram reaction missing chat.id".to_string())?;
    let message_id = rx
        .get("message_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "telegram reaction missing message_id".to_string())?;
    let emoji = rx
        .get("new_reaction")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|item| item.get("emoji"))
        .and_then(Value::as_str);
    let Some(emoji) = emoji else {
        return Ok(ParsedUpdate::Ignored {
            update_id,
            reason: "reaction_removed_or_custom",
        });
    };
    let canonical = ouro_chat_sense::reaction::from_platform(emoji).unwrap_or(emoji);
    Ok(ParsedUpdate::Inbound {
        update_id,
        callback_query_id: None,
        file: None,
        params: Box::new(InboundParams {
            idempotency_key: format!("tg:{update_id}:react:{message_id}"),
            transport: TRANSPORT.into(),
            conversation_id: chat_id.to_string(),
            thread_id: None,
            sender_external_id: sender_id.to_string(),
            sent_at: now_ms,
            content_blocks: vec![ContentBlock::Reaction {
                target_external_id: message_id.to_string(),
                name: canonical.into(),
            }],
            attachments: vec![],
            transport_meta: json!({
                "update_id": update_id,
                "message_id": message_id,
                "raw_emoji": emoji,
                "chat_type": rx["chat"]["type"],
            }),
        }),
    })
}

fn parse_callback_query(
    update_id: u64,
    cq: &serde_json::Map<String, Value>,
    now_ms: u64,
) -> Result<ParsedUpdate, String> {
    let cq_id = cq
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "callback_query missing id".to_string())?;
    let sender_id = cq
        .get("from")
        .and_then(|f| f.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "callback_query missing from.id".to_string())?;
    let chat_id = cq
        .get("message")
        .and_then(|m| m.get("chat"))
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "callback_query missing message.chat.id".to_string())?;
    let thread_id = cq.get("message").and_then(|msg| {
        msg.get("message_thread_id")
            .and_then(Value::as_i64)
            .filter(|_| msg.get("is_topic_message").and_then(Value::as_bool) == Some(true))
    });
    let data = cq.get("data").and_then(Value::as_str).unwrap_or("");
    let block = if let Some((decision, request_id, digest)) = decode_approval_callback(data) {
        ContentBlock::ApprovalAnswer {
            request_id,
            digest,
            decision,
        }
    } else if !data.trim().is_empty() {
        ContentBlock::Text {
            text: data.trim().into(),
        }
    } else {
        return Ok(ParsedUpdate::Ignored {
            update_id,
            reason: "empty_callback_data",
        });
    };
    Ok(ParsedUpdate::Inbound {
        update_id,
        callback_query_id: Some(cq_id.into()),
        file: None,
        params: Box::new(InboundParams {
            idempotency_key: format!("tg:{update_id}:cb:{cq_id}"),
            transport: TRANSPORT.into(),
            conversation_id: chat_id.to_string(),
            thread_id: thread_id.map(|id| id.to_string()),
            sender_external_id: sender_id.to_string(),
            sent_at: now_ms,
            content_blocks: vec![block],
            attachments: vec![],
            transport_meta: json!({
                "update_id": update_id,
                "callback_query_id": cq_id,
                "chat_type": cq["message"]["chat"]["type"],
            }),
        }),
    })
}
