//! Read-only conversation views. Looking at a restored bundle must not start the runtime,
//! adopt the database or promote a legacy history.

use super::{
    Daemon, DaemonError, HistoryAccess, Result, read_session_history, resume, session_history,
    spoken_text,
};
use ouro_arc::{ArcError, ArcStore, bundle_db_path};
use ouro_core::cut::cut;
use ouro_core::policy::ApprovalStage;
use ouro_core::{Message, Role, Trust};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub struct ConversationSummary {
    pub id: String,
    pub updated_at_ms: u64,
    pub message_count: usize,
    pub last_role: Option<Role>,
    pub last_preview: String,
}

pub struct ConversationPage {
    pub total: usize,
    pub sessions: Vec<ConversationSummary>,
    /// A partial listing from disk when the database could not be opened.
    pub store_error: Option<ArcError>,
}

/// A saved chat, for whoever opens it again.
pub struct SavedChat {
    /// The highest trust it was held at.
    pub held_at: Trust,
    /// What was said in it, oldest first and redacted; empty for a viewer below `held_at`.
    pub said: Vec<(Role, String)>,
    /// The approvals nobody answered, expired ones too: checkpoint id and digest. A call that was
    /// approved keeps that answer, so it isn't one of them.
    pub waiting: Vec<(String, String)>,
}

struct SavedHistory {
    id: String,
    updated_at_ms: u64,
    path: PathBuf,
}

fn ambiguous(id: &str, path: PathBuf) -> DaemonError {
    DaemonError::History {
        path,
        detail: format!("more than one history file names session `{id}`"),
    }
}

fn authoritative(store: Option<&ArcStore>, id: &str) -> Result<bool> {
    match store {
        Some(store) => Ok(store.has_authoritative_session_history(id)?),
        None => Ok(false),
    }
}

impl Daemon {
    /// The chat saved as `session`, for a viewer of trust `viewer`; `None` when nothing was saved.
    pub fn saved_chat(&self, session: &str, viewer: Trust) -> Result<Option<SavedChat>> {
        let history = self.inspect_conversation(session)?;
        if history.is_empty() {
            return Ok(None);
        }
        // A waiting note counts as it will once it's in the history.
        let notes = self.waiting_trusts(session)?.into_iter();
        let held_at = notes
            .map(|trust| trust.unwrap_or(Trust::Family))
            .fold(crate::recent_exchange::highest_trust(&history), Trust::max);
        let mut said = Vec::new();
        if viewer >= held_at {
            said = crate::recent_exchange::as_said(viewer, &history);
            for (_, text) in &mut said {
                *text = self.redactor.redact(text);
            }
        }
        let mut waiting = Vec::new();
        if let Some(store) = self.report_store()? {
            for approval in store.list_approvals(None)? {
                if approval.session_id == session && approval.stage == ApprovalStage::Pending {
                    waiting.push((approval.id, approval.digest));
                }
            }
        }
        Ok(Some(SavedChat {
            held_at,
            said,
            waiting,
        }))
    }

    /// The highest trust on record for what the next turn in `session` would read: its saved
    /// turns, and the notes of turns that could not be saved.
    pub fn recorded_trust(&self, session: &str) -> Result<Option<Trust>> {
        let history = self.inspect_conversation(session)?;
        let saved = crate::recent_exchange::recorded_trust(&history);
        let notes = self.waiting_trusts(session)?.into_iter();
        Ok(notes.fold(saved, Option::max))
    }

    fn waiting_trusts(&self, session: &str) -> Result<Vec<Option<Trust>>> {
        crate::outbound_record::waiting_trusts(self.bundle().root(), session).map_err(|detail| {
            DaemonError::History {
                path: self.history_path(session),
                detail,
            }
        })
    }

    /// The store for a report, which never sets it up or writes to it; `None` when there is none.
    pub(crate) fn report_store(&self) -> ouro_arc::Result<Option<ArcStore>> {
        match self.state.get() {
            Some(state) => Ok(Some((*state.arc).clone())),
            None => ArcStore::open_for_status(&bundle_db_path(self.bundle().root())),
        }
    }

    pub(super) fn inspect_conversation(&self, id: &str) -> Result<Vec<Message>> {
        let store = self.report_store()?;
        let path = self.history_path(id);
        // A legacy name is only ever taken from a regular directory entry. Never join
        // a caller's id (which can include slashes) onto the sessions directory.
        if super::sanitize(id) != id && !authoritative(store.as_ref(), id)? {
            let mut files =
                self.disk_histories(|name, file| name == id || file == path.as_path())?;
            if let Some(file) = files.pop() {
                if !files.is_empty() {
                    return Err(ambiguous(id, file.path));
                }
                return self.inspect_history(store.as_ref(), id, &file.path);
            }
        }
        self.inspect_history(store.as_ref(), id, &path)
    }

    fn inspect_history(
        &self,
        store: Option<&ArcStore>,
        id: &str,
        path: &Path,
    ) -> Result<Vec<Message>> {
        let mut messages = match store {
            Some(store) => session_history(
                store,
                id,
                self.bundle().root(),
                HistoryAccess::Inspect(path),
            )
            .map(|loaded| loaded.messages),
            None => read_session_history(path).map_err(super::HistoryLoadError::from),
        }
        .map_err(|error| super::history_load_error(path.into(), error))?;
        if let Some(store) = store {
            resume::hide_refused(store, &mut messages)?;
        } else if messages.iter().any(resume::needs_journal) {
            return Err(DaemonError::History {
                path: path.into(),
                detail: "cannot check turn refusals without a readable state/ouro.db".into(),
            });
        }
        messages.retain(|m| m.removed.as_deref() != Some(resume::REFUSED));
        Ok(messages)
    }

    fn disk_histories(&self, include: impl Fn(&str, &Path) -> bool) -> Result<Vec<SavedHistory>> {
        let mut files = Vec::new();
        let dir = self.bundle().root().join("state/sessions");
        let unreadable = |e: std::io::Error| DaemonError::History {
            path: dir.clone(),
            detail: e.to_string(),
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(files),
            Err(e) => return Err(unreadable(e)),
        };
        for entry in entries {
            let entry = entry.map_err(unreadable)?;
            let file = entry.file_name();
            let Some(name) = file.to_str().and_then(|n| n.strip_suffix(".history.json")) else {
                continue;
            };
            let path = entry.path();
            if !include(name, &path) || !entry.file_type().map_err(unreadable)?.is_file() {
                continue;
            }
            let id = self.canonical_session(name).into_owned();
            let updated = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            files.push(SavedHistory {
                id,
                updated_at_ms: updated,
                path,
            });
        }
        Ok(files)
    }

    fn saved_histories(&self, store: Option<&ArcStore>) -> Result<Vec<SavedHistory>> {
        let mut saved = BTreeMap::new();
        let mut mirrors = HashSet::new();
        if let Some(store) = store {
            for (id, updated_at_ms) in store.saved_history_times()? {
                let path = self.history_path(&id);
                mirrors.insert(path.clone());
                saved.insert(
                    id.clone(),
                    SavedHistory {
                        id,
                        updated_at_ms,
                        path,
                    },
                );
            }
        }
        // Skip hashed mirrors even without a sidecar. A legacy file may also spell a
        // stored id literally, so check its canonical id before adding a row.
        for file in self.disk_histories(|_, path| !mirrors.contains(path))? {
            if let Some(other) = saved.get_mut(&file.id) {
                if authoritative(store, &file.id)? {
                    continue;
                }
                // An unreconciled row needs the actual legacy path for its prefix check.
                // If it also has a hashed file, neither file can silently win.
                if !mirrors.contains(&other.path)
                    || other.path.try_exists().map_err(|e| DaemonError::History {
                        path: other.path.clone(),
                        detail: e.to_string(),
                    })?
                {
                    return Err(ambiguous(&file.id, file.path));
                }
                other.path = file.path;
                continue;
            }
            saved.insert(file.id.clone(), file);
        }
        let mut saved: Vec<_> = saved.into_values().collect();
        saved.sort_by_key(|s| Reverse(s.updated_at_ms));
        Ok(saved)
    }

    /// Membership and spelling suggestions need only the index, never another chat's messages.
    pub fn saved_conversation_ids(&self) -> Result<Vec<String>> {
        let store = self.report_store()?;
        Ok(self
            .saved_histories(store.as_ref())?
            .into_iter()
            .map(|s| s.id)
            .collect())
    }

    /// Who spoke last and what they said, past the tool calls and second looks after it.
    fn last_spoken(&self, history: &[Message]) -> Option<(Role, String)> {
        let spoken = (history.iter().rev())
            .map(|m| (m.role, spoken_text(m)))
            .find(|(_, text)| !text.trim().is_empty());
        spoken.map(|(role, text)| (role, cut(&self.redactor.redact_elsewhere(&text), 120)))
    }

    /// Most recent first. Fetch message counts and previews only for the requested page.
    pub fn conversation_summaries(&self, limit: usize) -> Result<ConversationPage> {
        let (store, store_error) = match self.report_store() {
            Ok(store) => (store, None),
            Err(error) => (None, Some(error)),
        };
        let saved = self.saved_histories(store.as_ref())?;
        let total = saved.len();
        if total == 0
            && let Some(error) = store_error
        {
            return Err(error.into());
        }
        let mut sessions = Vec::with_capacity(total.min(limit));
        for SavedHistory {
            id,
            updated_at_ms,
            path,
        } in saved.into_iter().take(limit)
        {
            let (message_count, last) = if let Some(store) = &store
                && let Some(tail) = store.session_history_tail(&id)?
                && !resume::needs_projection(store, &tail.ids)?
                && let last = self.last_spoken(&tail.last)
                && (last.is_some() || tail.count == tail.last.len())
            {
                (tail.count, last)
            } else {
                let history = self.inspect_history(store.as_ref(), &id, &path)?;
                (history.len(), self.last_spoken(&history))
            };
            let (last_role, last_preview) = last.unzip();
            sessions.push(ConversationSummary {
                id,
                updated_at_ms,
                message_count,
                last_role,
                last_preview: last_preview.unwrap_or_default(),
            });
        }
        Ok(ConversationPage {
            total,
            sessions,
            store_error,
        })
    }

    /// The Control API includes every message, in the original mirror filename order.
    pub fn list_conversations(&self) -> Result<Value> {
        let store = self.report_store()?;
        let mut saved = self.saved_histories(store.as_ref())?;
        saved.sort_by(|a, b| a.path.cmp(&b.path));
        let mut conversations = Vec::with_capacity(saved.len());
        for SavedHistory {
            id,
            updated_at_ms,
            path,
        } in saved
        {
            let history = self.inspect_history(store.as_ref(), &id, &path)?;
            let (last_role, last_preview) = self.last_spoken(&history).unzip();
            let last_preview = last_preview.unwrap_or_default();
            let messages: Vec<Value> = history
                .iter()
                .enumerate()
                .map(|(idx, m)| {
                    json!({
                        "id": format!("{id}-m-{idx}"),
                        "role": m.role,
                        "text": self.redactor.redact(&spoken_text(m)),
                    })
                })
                .collect();
            let mut row = json!({
                "id": id,
                "title": id,
                "preview": last_preview,
                "unread": false,
                "message_count": messages.len(),
                "last_role": last_role,
                "last_preview": last_preview,
                "updated_at_ms": updated_at_ms,
            });
            row["messages"] = Value::Array(messages);
            conversations.push(row);
        }
        let mut listing = json!({});
        listing["conversations"] = Value::Array(conversations);
        Ok(listing)
    }
}
