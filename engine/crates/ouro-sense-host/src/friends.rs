//! Friend adapter. The record shape is schema-compatible with the bundle's `friends/` files
//! (`ouro-friends`); the host only reads identity and trust from it.

use ouro_core::exec::Trust;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalId {
    pub provider: String,
    pub external_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendRecord {
    pub id: String,
    pub name: String,
    #[serde(alias = "trust")]
    pub trust_level: Trust,
    #[serde(default)]
    pub external_ids: Vec<ExternalId>,
}

pub trait FriendDirectory: Send + Sync {
    fn lookup(&self, transport: &str, external_id: &str) -> Option<FriendRecord>;
}

#[derive(Debug, Default)]
pub struct StaticFriends(pub Vec<FriendRecord>);

impl FriendDirectory for StaticFriends {
    fn lookup(&self, transport: &str, external_id: &str) -> Option<FriendRecord> {
        self.0
            .iter()
            .find(|f| {
                f.external_ids
                    .iter()
                    .any(|e| e.provider == transport && e.external_id == external_id)
            })
            .cloned()
    }
}

/// Reads `<bundle>/friends/*.json` on every lookup so trust changes apply to the next message.
/// Unreadable or malformed records are skipped, never trusted.
pub struct BundleFriends {
    dir: PathBuf,
}

impl BundleFriends {
    pub fn new(bundle: &std::path::Path) -> Self {
        Self {
            dir: bundle.join("friends"),
        }
    }
}

impl FriendDirectory for BundleFriends {
    fn lookup(&self, transport: &str, external_id: &str) -> Option<FriendRecord> {
        let mut entries: Vec<_> = std::fs::read_dir(&self.dir).ok()?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<FriendRecord>(&text) else {
                continue;
            };
            if record
                .external_ids
                .iter()
                .any(|e| e.provider == transport && e.external_id == external_id)
            {
                return Some(record);
            }
        }
        None
    }
}
