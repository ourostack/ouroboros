//! How much detail a person asked for in one chat. Said once, "less detail" or "more detail" holds
//! for that chat's later turns, after its history is trimmed or cleared, and for no other chat.

use crate::{HANDS_OFF_IN, TurnRequest, friends_living, sanitize, turn_sense};
use ouro_arc::ArcStore;
use serde::{Deserialize, Serialize};

const KIND: &str = "chat-detail";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Detail {
    Less,
    More,
}

/// The detail `text` asks for from now on, if it asks for any.
pub(crate) fn asked(text: &str) -> Option<Detail> {
    let text = text.trim().trim_end_matches(['.', '!', '?']).to_lowercase();
    let text = text.strip_prefix("please ").unwrap_or(&text);
    let text = text
        .strip_suffix(", please")
        .or_else(|| text.strip_suffix(" please"))
        .unwrap_or(text);
    let text = text.strip_suffix(" from now on").unwrap_or(text);
    match text {
        "less detail" | "fewer details" | "shorter answers" | "shorter replies" => {
            Some(Detail::Less)
        }
        "more" | "more detail" | "more details" | "longer answers" | "longer replies" => {
            Some(Detail::More)
        }
        _ => None,
    }
}

pub(crate) fn chat(req: &TurnRequest) -> Option<String> {
    let sense = turn_sense(req);
    if !HANDS_OFF_IN.contains(&sense) {
        return None;
    }
    // A Teams channel thread or Telegram topic has its own session and no send_message address.
    friends_living::room_of(req).or_else(|| {
        let (chat, _) = req.session.split_once('#')?;
        (chat.split_once(':')?.0 == sense).then(|| chat.to_owned())
    })
}

#[derive(Serialize, Deserialize)]
struct Choice {
    seq: u64,
    detail: Detail,
}

/// A replay may run after a later choice. Compare journal positions, not processing times.
pub(crate) fn remember(arc: &ArcStore, key: &str) -> ouro_arc::Result<()> {
    let joined = arc.joined_to(key)?;
    for key in std::iter::once(key).chain(joined.iter().map(String::as_str)) {
        let Some((sense, params)) = inbound(arc, key)? else {
            continue;
        };
        if ouro_sense_host::relay::is_relay(&params.transport_meta) {
            continue;
        }
        let [ouro_sense_sdk::ContentBlock::Text { text }] = params.content_blocks.as_slice() else {
            continue;
        };
        if let Some(detail) = asked(text) {
            let chat = format!("{sense}:{}", params.conversation_id);
            let seq = arc.inbound_sequence(key)?;
            save(arc, &chat, Choice { seq, detail })?;
        }
    }
    Ok(())
}

pub(crate) fn inbound(
    arc: &ArcStore,
    key: &str,
) -> ouro_arc::Result<Option<(String, ouro_sense_sdk::InboundParams)>> {
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1 AND json_type(payload, '$.params') = 'object'";
    let Some(mut payload) = arc.find_payload(sql, &[key])? else {
        return Ok(None);
    };
    let mut params: ouro_sense_sdk::InboundParams =
        serde_json::from_value(payload["params"].take())?;
    if let Some(count) = payload.get("original_block_count") {
        // told: the chat sees the file notice in the journaled turn; only the person's words belong in the quote.
        params
            .content_blocks
            .truncate(serde_json::from_value(count.clone())?);
    }
    if params.transport == "teams" && params.transport_meta["attachment_placeholder"] == true {
        params.content_blocks.clear();
    }
    let sense = payload["sense_id"].as_str().unwrap_or(&params.transport);
    if !HANDS_OFF_IN.contains(&sense) {
        return Ok(None);
    }
    Ok(Some((sense.into(), params)))
}

fn save(arc: &ArcStore, chat: &str, choice: Choice) -> ouro_arc::Result<()> {
    let id = sanitize(chat);
    arc.transaction(|tx| {
        let body = serde_json::to_value(&choice)?;
        if let Some(previous) = tx.get_record(KIND, &id)? {
            if serde_json::from_value::<Choice>(previous.body)?.seq < choice.seq {
                tx.cas_update(KIND, &id, previous.generation, &body)?;
            }
        } else {
            tx.put_record(KIND, &id, &body)?;
        }
        Ok(())
    })
}

pub(crate) fn saved(arc: &ArcStore, chat: &str) -> ouro_arc::Result<Option<Detail>> {
    let Some(record) = arc.get_record(KIND, &sanitize(chat))? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_value::<Choice>(record.body)?.detail))
}

/// The turn context's line for `detail`.
pub(crate) fn line(detail: Detail) -> &'static str {
    match detail {
        Detail::Less => {
            "detail: less. They asked for less detail in this chat: the answer and what they must do, nothing more, until they ask for more."
        }
        Detail::More => {
            "detail: more. They asked for more detail in this chat: with the answer, the reasons and steps behind it, until they ask for less."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_less_or_more_and_not_both_or_neither() {
        assert_eq!(asked("Less detail, please."), Some(Detail::Less));
        assert_eq!(asked("Please give me the result."), None);
        assert_eq!(asked("MORE DETAILS from now on."), Some(Detail::More));
        assert_eq!(asked("More"), Some(Detail::More));
        for text in [
            "Can you give me more detail on the Tuesday train?",
            "Send a more detailed plan",
            "No more detail needed, thanks",
            "I don't need more detail",
            "Less detail on fares, more detail on times",
        ] {
            assert_eq!(asked(text), None, "{text}");
        }
    }

    #[test]
    fn a_chat_keeps_what_it_last_asked_for_and_no_other_chat_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let choose = |seq, detail| save(&arc, "teams:a", Choice { seq, detail }).unwrap();
        assert_eq!(saved(&arc, "teams:a").unwrap(), None);
        choose(1, Detail::Less);
        assert_eq!(saved(&arc, "teams:a").unwrap(), Some(Detail::Less));
        assert_eq!(saved(&arc, "teams:b").unwrap(), None);
        choose(2, Detail::More);
        choose(1, Detail::Less);
        assert_eq!(saved(&arc, "teams:a").unwrap(), Some(Detail::More));
        choose(3, Detail::Less);
        choose(2, Detail::More);
        assert_eq!(saved(&arc, "teams:a").unwrap(), Some(Detail::Less));
    }
}
