//! Finds the one message in a chat that a send with no answer became.

use crate::api::BlueBubblesApi;
use crate::delivery::{hash, permanent, uncertain};
use ouro_sense_sdk::{RpcError, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// What was sent. The words themselves aren't kept, since this is written to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Text {
        digest: String,
    },
    File {
        name: String,
        bytes: u64,
        digest: String,
    },
}

impl Content {
    /// Without the spaces and line breaks around the words: BlueBubbles drops them from the texts
    /// it lists.
    pub(crate) fn text(text: &str) -> Self {
        Self::Text {
            digest: hash(text.trim().as_bytes()),
        }
    }
}

pub(crate) struct Sought<'a> {
    pub label: &'a str,
    pub chat: &'a str,
    pub reply: Option<&'a str>,
    pub content: &'a Content,
    pub temp: &'a str,
    pub since: u64,
    /// `None` misses no copy: it counts messages dated later too, and gives up on one that was
    /// edited or taken back, since it may have had these words.
    pub until: Option<u64>,
}

type Candidate<'a> = (Value, Option<(String, u64, &'a String)>);

impl Sought<'_> {
    fn unknown(&self) -> RpcError {
        uncertain(&format!("could not identify {} in the chat", self.label))
    }

    fn left(&self, deadline: Instant) -> Result<Duration, RpcError> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| self.unknown())
    }

    /// The message, when exactly one can be it. Whether it went out is the caller's to judge.
    pub fn find(&self, api: &BlueBubblesApi, deadline: Instant) -> Result<Value, RpcError> {
        let unknown = || self.unknown();
        let mut found = self.copies(api, deadline)?.into_iter();
        let (Some((row, blob)), None) = (found.next(), found.next()) else {
            return Err(unknown());
        };
        if let Some((blob, bytes, digest)) = blob {
            let data = api
                .download(&blob, bytes, Some(self.left(deadline)?))
                .map_err(|_| unknown())?;
            if hash(&data) != *digest {
                return Err(unknown());
            }
        }
        self.left(deadline)?;
        Ok(row)
    }

    /// Every message that can be it, each with its file's guid, size and digest.
    pub fn copies(
        &self,
        api: &BlueBubblesApi,
        deadline: Instant,
    ) -> Result<Vec<Candidate<'_>>, RpcError> {
        let unknown = || self.unknown();
        let rows = api
            .recovery_rows(self.chat, self.since, self.left(deadline)?)
            .map_err(|_| unknown())?;
        let mut found = Vec::new();
        let until = self.until.map_or(u64::MAX, |until| until.min(now_ms()));
        for row in rows {
            // Missing or malformed evidence cannot rule out a second matching message.
            if !row["isFromMe"].as_bool().ok_or_else(unknown)? {
                continue;
            }
            let at = row["dateCreated"].as_u64().ok_or_else(unknown)?;
            if !(self.since..=until).contains(&at) {
                continue;
            }
            if ["associatedMessageGuid", "threadOriginatorGuid", "text"]
                .iter()
                .any(|&field| !row[field].is_null() && !row[field].is_string())
                || ["dateRetracted", "dateEdited"]
                    .iter()
                    .any(|&field| !row[field].is_null() && !row[field].is_u64())
            {
                return Err(unknown());
            }
            if !row["chatGuid"].is_null() && row["chatGuid"] != self.chat
                || !row["chats"].is_null()
                    && !row["chats"].as_array().is_some_and(|chats| {
                        !chats.is_empty() && chats.iter().all(|c| c["guid"] == self.chat)
                    })
            {
                return Err(uncertain(
                    "the chat address could not be verified; check the current conversation_id",
                ));
            }
            let changed = !row["dateRetracted"].is_null() || !row["dateEdited"].is_null();
            if changed && self.until.is_none() {
                return Err(unknown());
            }
            if !row["associatedMessageGuid"].is_null()
                || changed
                || row["threadOriginatorGuid"] != json!(self.reply)
            {
                continue;
            }
            let attachments = row["attachments"].as_array().ok_or_else(unknown)?;
            if (attachments.is_empty() && !row["text"].is_string())
                || attachments.iter().any(|a| {
                    !a["transferName"].is_string()
                        || !a["totalBytes"].is_u64()
                        || a["guid"].as_str().is_none_or(|s| s.trim().is_empty())
                })
            {
                return Err(unknown());
            }
            let blob = match self.content {
                Content::Text { .. }
                    if attachments.is_empty()
                        && row["text"]
                            .as_str()
                            .is_some_and(|text| Content::text(text) == *self.content) =>
                {
                    None
                }
                Content::File {
                    name,
                    bytes,
                    digest,
                } if attachments.len() == 1
                    && (row["text"].is_null()
                        || matches!(row["text"].as_str(), Some("" | "\u{fffc}")))
                    && attachments[0]["transferName"] == name.as_str()
                    && attachments[0]["totalBytes"] == *bytes =>
                {
                    let guid = attachments[0]["guid"]
                        .as_str()
                        .filter(|g| !g.is_empty())
                        .ok_or_else(unknown)?;
                    Some((guid.to_string(), *bytes, digest))
                }
                _ => continue,
            };
            if !row["guid"].as_str().is_some_and(permanent)
                || !row["tempGuid"].is_null() && row["tempGuid"] != self.temp
            {
                return Err(unknown());
            }
            found.push((row, blob));
        }
        Ok(found)
    }
}
