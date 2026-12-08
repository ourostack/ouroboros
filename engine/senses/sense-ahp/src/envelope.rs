//! Prompt intake: peer-envelope parsing and the AHP message to Sense Protocol inbound mapping.

use ahp_types::state::Message;
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The Copilot app puts the model-facing text, including peer envelopes, under this `_meta` key.
pub const MODEL_TEXT_META_KEY: &str = "copilot.modelText";
const OPEN: &str = "<cross_session_message";
const CLOSE: &str = "</cross_session_message>";

const SESSION_ID_KEYS: &[&str] = &[
    "sender_session_id",
    "from_session_id",
    "session_id",
    "from_session",
    "sender",
    "from",
];
const TITLE_KEYS: &[&str] = &[
    "sender_title",
    "from_title",
    "session_title",
    "title",
    "from_name",
];

/// A `<cross_session_message ...>body</cross_session_message>` another session sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerEnvelope {
    pub body: String,
    pub attributes: BTreeMap<String, String>,
    pub sender_session_id: Option<String>,
    pub sender_title: Option<String>,
}

/// The prompt text to give the host plus the peer attribution, when there was an envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanPrompt {
    pub text: String,
    pub peer: Option<PeerEnvelope>,
}

/// Parses the first well-formed envelope in `model_text`; `None` when there is none.
pub fn parse_peer_envelope(model_text: &str) -> Option<PeerEnvelope> {
    let start = model_text.find(OPEN)?;
    let after_name = &model_text[start + OPEN.len()..];
    if !after_name.starts_with(|c: char| c.is_whitespace() || c == '>') {
        return None;
    }
    let (attributes, rest) = parse_attributes(after_name)?;
    let end = rest.find(CLOSE)?;
    let body = rest[..end].trim().to_string();
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| attributes.get(*k).filter(|v| !v.is_empty()).cloned())
    };
    Some(PeerEnvelope {
        sender_session_id: first(SESSION_ID_KEYS),
        sender_title: first(TITLE_KEYS),
        body,
        attributes,
    })
}

/// Reads `name="value"` pairs up to the closing `>`; returns them and the text after it.
fn parse_attributes(input: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut attrs = BTreeMap::new();
    let mut rest = input;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('>') {
            return Some((attrs, after));
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        if key.is_empty() || key.contains(|c: char| c.is_whitespace() || c == '>') {
            return None;
        }
        let value_part = rest[eq + 1..].trim_start();
        let quote = value_part
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''))?;
        let inner = &value_part[1..];
        let close = inner.find(quote)?;
        attrs.insert(key.to_string(), unescape(&inner[..close]));
        rest = &inner[close + 1..];
    }
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Strips a peer envelope out of `message._meta["copilot.modelText"]` when present; otherwise
/// the visible `message.text` is the prompt.
pub fn clean_prompt(message: &Message) -> CleanPrompt {
    let peer = message
        .meta
        .as_ref()
        .and_then(|m| m.get(MODEL_TEXT_META_KEY))
        .and_then(Value::as_str)
        .and_then(parse_peer_envelope);
    match peer {
        Some(env) => CleanPrompt {
            text: env.body.clone(),
            peer: Some(env),
        },
        None => CleanPrompt {
            text: message.text.clone(),
            peer: None,
        },
    }
}

/// Where a prompt came from, for the idempotency key and transport metadata.
pub struct PromptSource<'a> {
    pub chat: &'a str,
    pub client_id: &'a str,
    pub client_seq: Option<i64>,
    /// Stable id of the turn or pending message; with the channel it keys idempotency.
    pub item_id: &'a str,
    pub pending: bool,
    pub sent_at: u64,
}

/// Builds the Sense Protocol inbound for one accepted prompt. Sender identity is only
/// `transport` and `sender_external_id`; peer attribution rides along as evidence in
/// `transport_meta`.
pub fn inbound_for(source: &PromptSource<'_>, message: &Message) -> InboundParams {
    let prompt = clean_prompt(message);
    let key = if source.pending {
        format!("ahp:{}:pending:{}", source.chat, source.item_id)
    } else {
        format!("ahp:{}:{}", source.chat, source.item_id)
    };
    let mut ahp = json!({
        "channel": source.chat,
        "client_id": source.client_id,
        "item_id": source.item_id,
    });
    if let Some(obj) = ahp.as_object_mut() {
        if let Some(seq) = source.client_seq {
            obj.insert("client_seq".into(), json!(seq));
        }
        if let Ok(origin) = serde_json::to_value(&message.origin.kind) {
            obj.insert("message_origin".into(), origin);
        }
        if let Some(attachments) = message.attachments.as_ref().filter(|a| !a.is_empty())
            && let Ok(v) = serde_json::to_value(attachments)
        {
            obj.insert("attachments".into(), v);
        }
        if let Some(peer) = &prompt.peer {
            obj.insert(
                "peer".into(),
                json!({
                    "sender_session_id": peer.sender_session_id,
                    "sender_title": peer.sender_title,
                    "attributes": peer.attributes,
                }),
            );
        }
    }
    InboundParams {
        idempotency_key: key,
        transport: crate::TRANSPORT.into(),
        conversation_id: source.chat.into(),
        thread_id: None,
        sender_external_id: source.client_id.into(),
        sent_at: source.sent_at,
        content_blocks: vec![ContentBlock::Text { text: prompt.text }],
        attachments: vec![],
        transport_meta: json!({ "ahp": ahp }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ahp_types::state::{MessageKind, MessageOrigin};

    fn message(text: &str, model_text: Option<&str>) -> Message {
        let mut meta = serde_json::Map::new();
        if let Some(m) = model_text {
            meta.insert(MODEL_TEXT_META_KEY.into(), json!(m));
        }
        Message {
            text: text.into(),
            origin: MessageOrigin {
                kind: MessageKind::User,
            },
            attachments: None,
            model: None,
            agent: None,
            meta: Some(meta),
        }
    }

    #[test]
    fn strips_wrapper_and_keeps_attribution() {
        let text = "preamble <cross_session_message from_session_id=\"s-1\" from_title='Build &amp; Test' kind=\"ask\">\n  Please run the checks.\n</cross_session_message> trailing";
        let env = parse_peer_envelope(text).unwrap();
        assert_eq!(env.body, "Please run the checks.");
        assert_eq!(env.sender_session_id.as_deref(), Some("s-1"));
        assert_eq!(env.sender_title.as_deref(), Some("Build & Test"));
        assert_eq!(env.attributes["kind"], "ask");
    }

    #[test]
    fn clean_prompt_prefers_model_text_and_falls_back_to_visible_text() {
        let m = message(
            "visible",
            Some("<cross_session_message from=\"a\">hello</cross_session_message>"),
        );
        let clean = clean_prompt(&m);
        assert_eq!(clean.text, "hello");
        assert_eq!(clean.peer.unwrap().sender_session_id.as_deref(), Some("a"));

        let plain = clean_prompt(&message("visible", Some("no wrapper here")));
        assert_eq!(plain.text, "visible");
        assert!(plain.peer.is_none());
        assert_eq!(clean_prompt(&message("v", None)).text, "v");
    }

    #[test]
    fn malformed_envelopes_are_not_parsed() {
        for bad in [
            "<cross_session_message from=\"a\">never closed",
            "<cross_session_messages>x</cross_session_message>",
            "<cross_session_message from=a>x</cross_session_message>",
            "<cross_session_message from=\"a>x</cross_session_message>",
            "<cross_session_message =\"a\">x</cross_session_message>",
            "",
        ] {
            assert!(parse_peer_envelope(bad).is_none(), "{bad}");
        }
        assert!(
            parse_peer_envelope("<cross_session_message>bare</cross_session_message>").is_some()
        );
    }

    #[test]
    fn inbound_is_keyed_and_carries_only_evidence() {
        let m = message(
            "visible",
            Some(
                "<cross_session_message session_id=\"peer-9\" title=\"Peer\">body</cross_session_message>",
            ),
        );
        let p = inbound_for(
            &PromptSource {
                chat: "ahp-chat:/c1",
                client_id: "client-1",
                client_seq: Some(4),
                item_id: "t1",
                pending: false,
                sent_at: 7,
            },
            &m,
        );
        assert_eq!(p.idempotency_key, "ahp:ahp-chat:/c1:t1");
        assert_eq!(p.transport, "ahp");
        assert_eq!(p.conversation_id, "ahp-chat:/c1");
        assert_eq!(p.sender_external_id, "client-1");
        assert_eq!(
            p.content_blocks,
            vec![ContentBlock::Text {
                text: "body".into()
            }]
        );
        assert_eq!(
            p.transport_meta["ahp"]["peer"]["sender_session_id"],
            "peer-9"
        );
        assert_eq!(p.transport_meta["ahp"]["peer"]["sender_title"], "Peer");
        assert_eq!(p.transport_meta["ahp"]["client_seq"], 4);

        let pending = inbound_for(
            &PromptSource {
                chat: "ahp-chat:/c1",
                client_id: "client-1",
                client_seq: None,
                item_id: "q1",
                pending: true,
                sent_at: 7,
            },
            &message("later", None),
        );
        assert_eq!(pending.idempotency_key, "ahp:ahp-chat:/c1:pending:q1");
        assert!(pending.transport_meta["ahp"].get("peer").is_none());
    }
}
