//! Finds the one message in a chat that a send with no answer became.

use crate::api::BlueBubblesApi;
use crate::delivery::{hash, permanent, uncertain};
use crate::names::names;
use ouro_sense_sdk::{RpcError, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Instant;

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
    /// Files, each with its name, size and digest, and the text under them in one message.
    Together {
        files: Vec<(String, u64, String)>,
        digest: String,
    },
}

/// A message's text without the mark Messages puts where each attachment sits.
fn words(text: &str) -> String {
    text.replace('\u{fffc}', "")
}

impl Content {
    pub(crate) fn together(files: Vec<(String, u64, String)>, text: &str) -> Self {
        Self::Together {
            files,
            digest: hash(words(text).as_bytes()),
        }
    }

    /// Each file's name, size and digest.
    fn files(&self) -> Vec<(&str, u64, &str)> {
        match self {
            Self::Text { .. } => vec![],
            Self::File {
                name,
                bytes,
                digest,
            } => vec![(name, *bytes, digest)],
            Self::Together { files, .. } => {
                files.iter().map(|(n, b, d)| (&**n, *b, &**d)).collect()
            }
        }
    }

    fn says(&self, text: &str) -> bool {
        match self {
            Self::Text { digest } => hash(text.as_bytes()) == *digest,
            Self::File { .. } => words(text).is_empty(),
            Self::Together { digest, .. } => hash(words(text).as_bytes()) == *digest,
        }
    }

    pub(crate) fn text(text: &str) -> Self {
        Self::Text {
            digest: hash(text.as_bytes()),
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
    pub until: u64,
}

impl Sought<'_> {
    /// The message, when exactly one can be it. Whether it went out is the caller's to judge.
    pub fn find(&self, api: &BlueBubblesApi, deadline: Instant) -> Result<Value, RpcError> {
        let unknown = || uncertain(&format!("could not identify {} in the chat", self.label));
        let left = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|t| !t.is_zero())
                .ok_or_else(unknown)
        };
        let rows = api
            .recovery_rows(self.chat, self.since, left()?)
            .map_err(|_| unknown())?;
        let mut found = None;
        let until = self.until.min(now_ms());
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
            if !row["chatGuid"].is_null() && !names(&row["chatGuid"], self.chat)
                || !row["chats"].is_null()
                    && !row["chats"].as_array().is_some_and(|chats| {
                        !chats.is_empty() && chats.iter().all(|c| names(&c["guid"], self.chat))
                    })
            {
                return Err(uncertain(
                    "the chat address could not be verified; check the current conversation_id",
                ));
            }
            if !row["associatedMessageGuid"].is_null()
                || !row["dateRetracted"].is_null()
                || !row["dateEdited"].is_null()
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
            let mut wanted = self.content.files();
            wanted.sort_unstable();
            let mut held: Vec<_> = attachments
                .iter()
                .filter_map(|a| Some((a["transferName"].as_str()?, a["totalBytes"].as_u64()?)))
                .collect();
            held.sort_unstable();
            if attachments.len() != wanted.len()
                || !held.into_iter().eq(wanted.iter().map(|f| (f.0, f.1)))
                || !self.content.says(row["text"].as_str().unwrap_or_default())
            {
                continue;
            }
            if !row["guid"].as_str().is_some_and(permanent)
                || found.is_some()
                || !row["tempGuid"].is_null() && row["tempGuid"] != self.temp
            {
                return Err(unknown());
            }
            found = Some(row);
        }
        let row = found.ok_or_else(unknown)?;
        let mut digests = Vec::new();
        for file in row["attachments"].as_array().into_iter().flatten() {
            let blob = file["guid"].as_str().ok_or_else(unknown)?;
            let bytes = file["totalBytes"].as_u64().ok_or_else(unknown)?;
            let data = api
                .download(blob, bytes, Some(left()?))
                .map_err(|_| unknown())?;
            digests.push(hash(&data));
        }
        digests.sort_unstable();
        let mut wanted: Vec<_> = self.content.files().into_iter().map(|f| f.2).collect();
        wanted.sort_unstable();
        if digests != wanted {
            return Err(unknown());
        }
        left()?;
        Ok(row)
    }
}
