//! The state file: every AHP session with its chats, finished turns and pending messages. A
//! chat URI is the Sense Protocol `conversation_id`, so keeping it across a restart keeps each
//! client session reaching the same Ouroboros conversation. The file is written whole to a sibling
//! temporary file and renamed into place, so a crash leaves the previous version. A file that
//! does not parse stops the sense instead of silently forgetting every session.

use super::{Chat, Delivery, PRIMARY_SESSION, Session, State, TURN_HISTORY_CAP};
use crate::util::{CHAT_PREFIX, SESSION_PREFIX};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StateFile {
    version: u32,
    /// The id counter, so ids minted after a restart never repeat earlier ones.
    ids: u64,
    sessions: Vec<SavedSession>,
    /// Outbound idempotency keys already shown, so a host retry is not shown twice.
    receipts: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedSession {
    uri: String,
    title: String,
    provider: String,
    working_directories: Vec<String>,
    created_at: String,
    modified_at: String,
    default_chat: String,
    primary: bool,
    chats: Vec<SavedChat>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedChat {
    uri: String,
    title: String,
    modified_at: String,
    turns: Vec<Value>,
    /// Turn and pending-message ids already accepted, so a client's retry stays a no-op.
    seen: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    queued: Vec<super::QueuedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    steering: Option<super::QueuedItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inflight: Vec<super::QueuedItem>,
}

/// Earlier versions saved response parts tagged `type` instead of AHP's `kind`, which clients
/// skip as unknown parts. Restoring renames the tag so those turns show again.
fn retag_parts(mut turn: Value) -> Value {
    if let Some(Value::Array(parts)) = turn.get_mut("responseParts") {
        for part in parts.iter_mut().filter_map(Value::as_object_mut) {
            if !part.contains_key("kind")
                && let Some(tag) = part.remove("type")
            {
                part.insert("kind".into(), tag);
            }
        }
    }
    turn
}

/// Reads the state file; `Ok(None)` when there is none yet.
pub(super) fn load(path: &Path) -> Result<Option<StateFile>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "cannot read AHP state file {}: {e}",
                path.display()
            ));
        }
    };
    let file: StateFile = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "AHP state file {} is corrupt ({e}); move it aside to start with no saved sessions",
            path.display()
        )
    })?;
    if file.version != VERSION {
        return Err(format!(
            "AHP state file {} is version {}; this sense reads version {VERSION}",
            path.display(),
            file.version
        ));
    }
    Ok(Some(file))
}

/// Writes the whole state to `path` through a temporary file beside it.
pub(super) fn save(path: &Path, state: &State) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec(&state.to_file()).map_err(std::io::Error::other)?;
        let tmp = temporary(path);
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| format!("cannot save AHP state to {}: {e}", path.display()))
}

fn temporary(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

impl State {
    fn to_file(&self) -> StateFile {
        let chat = |c: &Chat| {
            let mut seen: Vec<String> = c.seen.iter().cloned().collect();
            seen.sort();
            SavedChat {
                uri: c.uri.clone(),
                title: c.title.clone(),
                modified_at: c.modified_at.clone(),
                turns: c.turns.clone(),
                seen,
                queued: c.queued.iter().cloned().collect(),
                steering: c.steering.as_ref().map(|s| s.item.clone()),
                inflight: c.inflight.clone(),
            }
        };
        StateFile {
            version: VERSION,
            ids: self.ids,
            sessions: self
                .sessions
                .iter()
                .map(|s| SavedSession {
                    uri: s.uri.clone(),
                    title: s.title.clone(),
                    provider: s.provider.clone(),
                    working_directories: s.working_directories.clone(),
                    created_at: s.created_at.clone(),
                    modified_at: s.modified_at.clone(),
                    default_chat: s.default_chat.clone(),
                    primary: s.primary,
                    chats: s
                        .chats
                        .iter()
                        .filter_map(|uri| self.chats.get(uri))
                        .map(chat)
                        .collect(),
                })
                .collect(),
            receipts: self
                .receipts
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// Puts the saved sessions back. The primary session keeps the working directories this
    /// run was started with; its chat history comes back like every other chat's.
    pub(super) fn restore(&mut self, file: StateFile) -> Result<(), String> {
        let mut uris = HashSet::new();
        for s in &file.sessions {
            if s.primary != (s.uri == PRIMARY_SESSION) {
                return Err(format!("session {} is marked primary wrongly", s.uri));
            }
            if !s.uri.starts_with(SESSION_PREFIX) || !uris.insert(s.uri.as_str()) {
                return Err(format!("session URI {} is invalid or repeated", s.uri));
            }
            if !s.chats.iter().any(|c| c.uri == s.default_chat) {
                return Err(format!("session {} lost its default chat", s.uri));
            }
            for c in &s.chats {
                if !c.uri.starts_with(CHAT_PREFIX) || !uris.insert(c.uri.as_str()) {
                    return Err(format!("chat URI {} is invalid or repeated", c.uri));
                }
            }
        }
        self.ids = self.ids.max(file.ids);
        self.receipts = file.receipts.into_iter().collect();
        for s in file.sessions {
            let chats: Vec<String> = s.chats.iter().map(|c| c.uri.clone()).collect();
            for c in s.chats {
                let mut chat = Chat::new(c.uri.clone(), c.title, c.modified_at);
                let excess = c.turns.len().saturating_sub(TURN_HISTORY_CAP);
                chat.turns = c.turns.into_iter().skip(excess).map(retag_parts).collect();
                chat.loaded_from = chat.turns.len().saturating_sub(super::SNAPSHOT_TURNS);
                chat.seen = c.seen.into_iter().collect();
                // No turn runs yet, so a steering message is next in line, after the message it
                // was meant to follow.
                chat.queued = c
                    .inflight
                    .into_iter()
                    .chain(c.steering)
                    .chain(c.queued)
                    .collect();
                self.chats.insert(c.uri, chat);
            }
            if let Some(primary) = self.sessions.iter_mut().find(|p| s.primary && p.primary) {
                primary.created_at = s.created_at;
                primary.modified_at = s.modified_at;
                primary.chats = chats;
                primary.default_chat = s.default_chat;
                continue;
            }
            self.sessions.push(Session {
                uri: s.uri,
                title: s.title,
                provider: s.provider,
                working_directories: s.working_directories,
                created_at: s.created_at,
                modified_at: s.modified_at,
                chats,
                default_chat: s.default_chat,
                active_clients: Vec::new(),
                primary: false,
            });
        }
        Ok(())
    }

    /// Saves the state file when something it holds changed. A failed save is retried on
    /// the next change and reported to the host as the sense's health until one succeeds.
    pub(super) fn flush(&mut self) {
        let Some(path) = self.store.clone().filter(|_| self.dirty) else {
            return;
        };
        match save(&path, self) {
            Ok(()) => {
                self.dirty = false;
                if self.save_error.take().is_some() {
                    self.send_to_host(Delivery::Health(None));
                }
            }
            Err(e) => {
                let problem = format!(
                    "{e}; sessions and chats changed since the last save are lost if the sense \
                     restarts"
                );
                if self.save_error.as_deref() != Some(problem.as_str()) {
                    self.save_error = Some(problem.clone());
                    self.send_to_host(Delivery::Health(Some(problem)));
                }
            }
        }
    }
}
