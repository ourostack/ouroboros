//! How much detail a person asked for in one chat. Said once, "less detail" or "more detail" holds
//! for that chat's later turns, after its history is trimmed or cleared, and for no other chat.

use crate::{HANDS_OFF_IN, TurnRequest, friends_living, sanitize, turn_sense};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

pub(crate) fn from_inbound(payload: &serde_json::Value) -> Option<Detail> {
    let params: ouro_sense_sdk::InboundParams =
        serde_json::from_value(payload.get("params")?.clone()).ok()?;
    if ouro_sense_host::relay::is_relay(&params.transport_meta) {
        return None;
    }
    let [ouro_sense_sdk::ContentBlock::Text { text }] = params.content_blocks.as_slice() else {
        return None;
    };
    asked(text)
}

fn path(bundle_root: &Path, session: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("chat-detail")
        .join(format!("{}.json", sanitize(session)))
}

/// What `session`'s chat last asked for.
pub(crate) fn saved(bundle_root: &Path, session: &str) -> std::io::Result<Option<Detail>> {
    match std::fs::read_to_string(path(bundle_root, session)) {
        Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Keeps `detail` for `session`'s chat.
pub(crate) fn save(bundle_root: &Path, session: &str, detail: Detail) -> std::io::Result<()> {
    let path = path(bundle_root, session);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::models::write_atomically(&path, &serde_json::to_string(&detail)?)
        .map_err(std::io::Error::other)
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
        assert_eq!(saved(dir.path(), "teams:a").unwrap(), None);
        save(dir.path(), "teams:a", Detail::Less).unwrap();
        assert_eq!(saved(dir.path(), "teams:a").unwrap(), Some(Detail::Less));
        assert_eq!(saved(dir.path(), "teams:b").unwrap(), None);
        save(dir.path(), "teams:a", Detail::More).unwrap();
        assert_eq!(saved(dir.path(), "teams:a").unwrap(), Some(Detail::More));
    }
}
