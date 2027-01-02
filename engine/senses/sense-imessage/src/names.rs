//! What this Mac's Messages calls each chat with one person.
//!
//! The host knows such a chat by one of its two names ([`ouro_sense_sdk::chat_names`]), and
//! Messages may write either. It is asked with the one it last used.

use crate::outbound::lock;
use ouro_sense_sdk::{
    OffsetFile,
    chat_names::{one_chat, other_name},
};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Names {
    used: Mutex<BTreeSet<String>>,
    file: Option<OffsetFile<BTreeSet<String>>>,
}

impl Names {
    /// Starts from what an earlier run left in `path`, and keeps it there.
    pub(crate) fn kept_in(path: PathBuf) -> Self {
        let file = OffsetFile::new(path);
        let used = file.load().unwrap_or_else(|e| {
            eprintln!("sense-imessage: the chats' names can't be read: {e}");
            None
        });
        Self {
            used: Mutex::new(used.unwrap_or_default()),
            file: Some(file),
        }
    }

    /// Messages wrote in `chat` under this name.
    pub(crate) fn heard(&self, chat: &str) {
        let Some(other) = other_name(chat) else {
            return;
        };
        let mut used = lock(&self.used);
        if !used.insert(chat.into()) {
            return;
        }
        used.remove(&other);
        if let Some(file) = &self.file
            && let Err(e) = file.save(&used)
        {
            eprintln!("sense-imessage: a chat's name can't be kept: {e}");
        }
    }

    /// The name to ask for `chat` by: the one given, until Messages has used the other.
    pub(crate) fn of(&self, chat: &str) -> String {
        other_name(chat)
            .filter(|other| lock(&self.used).contains(other))
            .unwrap_or_else(|| chat.into())
    }
}

/// Whether BlueBubbles' `guid` names `chat`.
pub(crate) fn names(guid: &serde_json::Value, chat: &str) -> bool {
    guid.as_str().is_some_and(|guid| one_chat(guid, chat))
}
