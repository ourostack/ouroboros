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
    /// Migrated Teams records carry the AAD tenant next to the object id.
    #[serde(default, alias = "tenant_id", skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

fn normalize_phone_handle(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_plus = trimmed.starts_with('+');
    let mut digits = String::with_capacity(trimmed.len());
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if ch == '+' {
            if idx != 0 {
                return None;
            }
        } else if matches!(ch, '-' | '(' | ')' | '.' | ' ') {
            continue;
        } else {
            return None;
        }
    }
    if !(7..=15).contains(&digits.len()) {
        return None;
    }
    if !has_plus && digits.len() == 10 {
        return Some(format!("1{digits}"));
    }
    Some(digits)
}

fn handles_match_phone_or_ci(stored: &str, incoming: &str) -> bool {
    let stored_t = stored.trim();
    let incoming_t = incoming.trim();
    if stored_t.is_empty() || incoming_t.is_empty() {
        return false;
    }
    if let (Some(a), Some(b)) = (
        normalize_phone_handle(stored_t),
        normalize_phone_handle(incoming_t),
    ) {
        return a == b;
    }
    stored_t.eq_ignore_ascii_case(incoming_t)
}

impl ExternalId {
    /// Whether this stored identity matches the inbound sender.
    ///
    /// Supports migrated v1 provider aliases strictly per transport (never matching across
    /// unrelated transports). A stored tenant must equal the inbound tenant (case-insensitively);
    /// an inbound sender without one never matches a tenant-bound record.
    pub fn matches(&self, transport: &str, external_id: &str, tenant: Option<&str>) -> bool {
        if let Some(expected_tenant) = self.tenant_id.as_deref() {
            let expected = expected_tenant.trim();
            if expected.is_empty() {
                return false;
            }
            let Some(actual) = tenant.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            if !actual.eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        match transport {
            "teams" => {
                matches!(self.provider.as_str(), "teams" | "aad")
                    && !external_id.trim().is_empty()
                    && self
                        .external_id
                        .trim()
                        .eq_ignore_ascii_case(external_id.trim())
            }
            "imessage" => {
                matches!(
                    self.provider.as_str(),
                    "imessage" | "imessage-handle" | "bluebubbles"
                ) && handles_match_phone_or_ci(&self.external_id, external_id)
            }
            "mail" => {
                matches!(self.provider.as_str(), "mail" | "email" | "email-address")
                    && !external_id.trim().is_empty()
                    && self
                        .external_id
                        .trim()
                        .eq_ignore_ascii_case(external_id.trim())
            }
            "a2a" => {
                matches!(self.provider.as_str(), "a2a" | "a2a-agent")
                    && self.external_id == external_id
            }
            "voice" | "pstn" => {
                matches!(self.provider.as_str(), "voice" | "pstn" | "phone")
                    && handles_match_phone_or_ci(&self.external_id, external_id)
            }
            _ => self.provider == transport && self.external_id == external_id,
        }
    }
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
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord>;

    fn lookup(&self, transport: &str, external_id: &str) -> Option<FriendRecord> {
        self.lookup_in_tenant(transport, external_id, None)
    }
}

#[derive(Debug, Default)]
pub struct StaticFriends(pub Vec<FriendRecord>);

impl FriendDirectory for StaticFriends {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        self.0
            .iter()
            .find(|f| {
                f.external_ids
                    .iter()
                    .any(|e| e.matches(transport, external_id, tenant))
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
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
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
                .any(|e| e.matches(transport, external_id, tenant))
            {
                return Some(record);
            }
        }
        None
    }
}
