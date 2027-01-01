//! State shared by the webhook (which learns conversations) and the outbound handler (which
//! replies into them). Everything is bounded so a busy tenant cannot grow it forever.

use crate::activity::{Account, url_allowed};
use crate::card::ApprovalChoice;
use crate::connector::ConversationRef;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn emit(
    sink: &dyn ouro_sense_sdk::telemetry::TelemetrySink,
    name: &str,
    level: ouro_sense_sdk::telemetry::Level,
    attrs: &[(&str, serde_json::Value)],
) {
    let mut ev = ouro_sense_sdk::telemetry::TelemetryEvent::new(
        "sense_teams",
        name,
        level,
        ouro_sense_sdk::now_ms(),
    );
    for (k, v) in attrs {
        ev = ev.attr(k, v.clone());
    }
    sink.emit(ev);
}

/// Insertion-ordered map that evicts the oldest entry past its capacity.
pub(crate) struct Bounded<T> {
    capacity: usize,
    order: VecDeque<String>,
    items: HashMap<String, T>,
}

impl<T> Bounded<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            items: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: &str, value: T) {
        if self.items.insert(key.to_string(), value).is_none() {
            self.order.push_back(key.to_string());
            while self.order.len() > self.capacity {
                if let Some(old) = self.order.pop_front() {
                    self.items.remove(&old);
                }
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.items.get(key)
    }

    pub fn remove(&mut self, key: &str) -> Option<T> {
        let v = self.items.remove(key);
        if v.is_some() {
            self.order.retain(|k| k != key);
        }
        v
    }

    /// Every entry, oldest first.
    pub fn entries(&self) -> Vec<(String, T)>
    where
        T: Clone,
    {
        let held = |key: &String| Some((key.clone(), self.items.get(key)?.clone()));
        self.order.iter().filter_map(held).collect()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.items.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Entries oldest first.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.order
            .iter()
            .filter_map(|k| self.items.get(k).map(|v| (k, v)))
    }
}

/// Most conversations remembered, in memory and on disk; the oldest learned is dropped past
/// this, so a busy tenant cannot grow either forever.
pub const MAX_CONVERSATIONS: usize = 4096;

/// On-disk JSON entry for `--conversations-file`: enables proactive outbound sends on boot for
/// known conversations and persists newly verified inbound `serviceUrl`s across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredConversationRef {
    pub service_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
}

pub struct Hub {
    conversations: Mutex<Bounded<ConversationRef>>,
    options: Mutex<Bounded<Vec<Option<ApprovalChoice>>>>,
    heard: Mutex<Bounded<String>>,
    paused: AtomicBool,
    conversations_file: Option<PathBuf>,
    persisted: Mutex<Bounded<StoredConversationRef>>,
    file_lock: Mutex<()>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        Self {
            conversations: Mutex::new(Bounded::new(MAX_CONVERSATIONS)),
            options: Mutex::new(Bounded::new(1024)),
            heard: Mutex::new(Bounded::new(MAX_CONVERSATIONS)),
            paused: AtomicBool::new(false),
            conversations_file: None,
            persisted: Mutex::new(Bounded::new(MAX_CONVERSATIONS)),
            file_lock: Mutex::new(()),
        }
    }

    /// Creates a `Hub` backed by `--conversations-file`, loading any pre-existing conversation
    /// references immediately so proactive outbound Teams messages work right on boot.
    pub fn with_conversations_file(
        path: PathBuf,
        allow_loopback_http: bool,
        default_bot_id: Option<&str>,
    ) -> std::io::Result<Self> {
        let mut hub = Self::new();
        if path.is_file() {
            let text = std::fs::read_to_string(&path)?;
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let map: BTreeMap<String, StoredConversationRef> = serde_json::from_str(trimmed)
                    .map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("invalid conversations file `{}`: {e}", path.display()),
                        )
                    })?;
                let mut convs = lock(&hub.conversations);
                let mut persisted = lock(&hub.persisted);
                for (conv_id, entry) in map {
                    if conv_id.trim().is_empty() {
                        continue;
                    }
                    if !url_allowed(&entry.service_url, allow_loopback_http) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "disallowed service_url `{}` for conversation `{conv_id}`",
                                entry.service_url
                            ),
                        ));
                    }
                    let bot_id = entry
                        .bot_id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| default_bot_id.map(str::to_string))
                        .unwrap_or_default();
                    convs.insert(
                        &conv_id,
                        ConversationRef {
                            service_url: entry.service_url.clone(),
                            bot: Account {
                                id: bot_id,
                                name: entry.bot_name.clone(),
                                aad_object_id: None,
                            },
                            user: Account {
                                id: entry.user_id.clone().unwrap_or_default(),
                                name: entry.user_name.clone(),
                                aad_object_id: None,
                            },
                        },
                    );
                    persisted.insert(&conv_id, entry);
                }
            }
        }
        hub.conversations_file = Some(path);
        Ok(hub)
    }

    pub fn conversations_file(&self) -> Option<&Path> {
        self.conversations_file.as_deref()
    }

    /// Conversation references kept in the conversations file (loaded or learned since).
    pub fn persisted_count(&self) -> usize {
        lock(&self.persisted).len()
    }

    pub fn remember(&self, conv_id: &str, r: ConversationRef) {
        lock(&self.conversations).insert(conv_id, r);
    }

    /// Remembers a verified inbound conversation reference and, if `--conversations-file` is
    /// configured and the entry changed, atomically persists the updated map to disk.
    pub fn remember_verified(
        &self,
        conv_id: &str,
        r: ConversationRef,
        tenant_id: Option<&str>,
    ) -> std::io::Result<()> {
        let non_empty = |s: &str| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        };
        let next = StoredConversationRef {
            service_url: r.service_url.clone(),
            bot_id: non_empty(&r.bot.id),
            bot_name: r.bot.name.clone().filter(|s| !s.trim().is_empty()),
            tenant_id: tenant_id.and_then(non_empty),
            user_id: non_empty(&r.user.id),
            user_name: r.user.name.clone().filter(|s| !s.trim().is_empty()),
        };
        lock(&self.conversations).insert(conv_id, r);
        let Some(path) = &self.conversations_file else {
            return Ok(());
        };
        let _io_guard = lock(&self.file_lock);
        let snapshot = {
            let mut persisted = lock(&self.persisted);
            let mut merged = next;
            if let Some(prev) = persisted.get(conv_id) {
                if merged.bot_id.is_none() {
                    merged.bot_id.clone_from(&prev.bot_id);
                }
                if merged.bot_name.is_none() {
                    merged.bot_name.clone_from(&prev.bot_name);
                }
                if merged.tenant_id.is_none() {
                    merged.tenant_id.clone_from(&prev.tenant_id);
                }
                if merged.user_id.is_none() {
                    merged.user_id.clone_from(&prev.user_id);
                }
                if merged.user_name.is_none() {
                    merged.user_name.clone_from(&prev.user_name);
                }
                if *prev == merged {
                    return Ok(());
                }
            }
            persisted.insert(conv_id, merged);
            persisted
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        write_conversations_atomic(path, &snapshot)
    }

    pub fn conversation(&self, conv_id: &str) -> Option<ConversationRef> {
        lock(&self.conversations).get(conv_id).cloned()
    }

    /// Notes the newest message a person sent in a conversation.
    pub fn heard(&self, conv_id: &str, message_id: &str) {
        lock(&self.heard).insert(conv_id, message_id.to_string());
    }

    pub fn last_heard(&self, conv_id: &str) -> Option<String> {
        lock(&self.heard).get(conv_id).cloned()
    }

    pub fn offer_options(&self, conv_id: &str, options: Vec<Option<ApprovalChoice>>) {
        lock(&self.options).insert(conv_id, options);
    }

    /// Consumes the numbered fallback option a user typed, if it names an answerable one.
    pub fn take_option(&self, conv_id: &str, number: usize) -> Option<ApprovalChoice> {
        let mut options = lock(&self.options);
        let choice = options.get(conv_id)?.get(number.checked_sub(1)?)?.clone()?;
        options.remove(conv_id);
        Some(choice)
    }

    /// Checks a pressed card button against the latest card this sense sent into the
    /// conversation. A match comes back as drawn, so the decision is the button's and not
    /// whatever the payload claims, and the card's options are spent so neither another press
    /// nor a typed number answers it twice. `None` when nothing offered matches (an older
    /// card, or one sent before a restart); the host still checks the digest itself.
    pub fn take_pressed(&self, conv_id: &str, pressed: &ApprovalChoice) -> Option<ApprovalChoice> {
        let mut options = lock(&self.options);
        let choice = options
            .get(conv_id)?
            .iter()
            .flatten()
            .find(|c| c.action_id == pressed.action_id && c.digest == pressed.digest)?
            .clone();
        options.remove(conv_id);
        Some(choice)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

fn write_conversations_atomic(
    path: &Path,
    map: &BTreeMap<String, StoredConversationRef>,
) -> std::io::Result<()> {
    let mut body = serde_json::to_vec_pretty(map)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    body.push(b'\n');
    write_atomic(path, &body)
}

/// Writes `path` whole or not at all, readable by this user only, and on disk once it returns.
pub(crate) fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("conversations.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(body)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    // The new name is on disk only once its folder is.
    #[cfg(unix)]
    std::fs::File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}
