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

/// Whether two iMessage addresses are the same number or email, however each is written.
pub fn same_address(a: &str, b: &str) -> bool {
    handles_match_phone_or_ci(a, b)
}

/// `raw` from a contact card the way iMessage writes an address, or `None` when it isn't a whole
/// number or an email. A number without its country code is taken for one only at the 10 digits
/// [`same_address`] reads as North American.
pub fn reachable_address(raw: &str) -> Option<String> {
    // Contacts puts invisible marks and no-break spaces in numbers.
    let plain: String = raw.chars().filter(char::is_ascii).collect();
    let plain = plain.trim();
    if raw.contains('@') {
        return (!raw.trim().contains(char::is_whitespace)).then(|| raw.trim().to_lowercase());
    }
    let digits = normalize_phone_handle(plain)?;
    // No North American area code starts with 0 or 1.
    let whole = plain.starts_with('+')
        || (digits.len() == 11 && digits.starts_with('1') && digits.as_bytes()[1] >= b'2');
    whole.then(|| format!("+{digits}"))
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
            // `ouro friend link` saves v1's name for it.
            "telegram" => {
                matches!(self.provider.as_str(), "telegram" | "telegram-user")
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
    /// `human` or `agent`, as the bundle's record says; absent on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `unverified`, `active` or `revoked`; absent on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_state: Option<String>,
}

impl FriendRecord {
    /// Whether this person was let in once and then shut out.
    pub fn revoked(&self) -> bool {
        self.admission_state.as_deref() == Some("revoked")
    }

    /// Whether this record can be the owner: a Family human with an id on this machine's own
    /// account (provider `local`).
    fn could_own(&self) -> bool {
        self.trust_level == Trust::Family
            && self.kind.as_deref() == Some("human")
            && self.external_ids.iter().any(|e| e.provider == "local")
    }
}

/// The one friend who owns the agent among `records`: the only Family human with a `local`
/// id. None when no record, or more than one person, qualifies.
pub fn owner_of(records: impl IntoIterator<Item = FriendRecord>) -> Option<FriendRecord> {
    let mut owners = records.into_iter().filter(FriendRecord::could_own);
    let first = owners.next()?;
    owners.all(|o| o.id == first.id).then_some(first)
}

/// What a family member's contacts say of an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAs {
    /// `saved as Kit in Pat's contacts`.
    pub name: String,
    /// Which friend records the card fits, when that is more than one.
    pub unsure: Option<String>,
}

impl std::fmt::Display for SavedAs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)?;
        match &self.unsure {
            Some(unsure) => write!(f, "; {unsure}"),
            None => Ok(()),
        }
    }
}

pub trait FriendDirectory: Send + Sync {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord>;

    /// Every friend record that claims an address, so callers can report ambiguity without
    /// treating the first matching file as authoritative.
    fn matching_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Vec<FriendRecord> {
        self.records()
            .into_iter()
            .filter(|friend| {
                friend
                    .external_ids
                    .iter()
                    .any(|id| id.matches(transport, external_id, tenant))
            })
            .collect()
    }

    fn lookup(&self, transport: &str, external_id: &str) -> Option<FriendRecord> {
        self.lookup_in_tenant(transport, external_id, None)
    }

    /// The DID an agent signs with now, when `external_id` is one it signed with before: where to
    /// write to it, and whose old chat that is. Never who a message is from, which is
    /// [`Self::lookup`]'s to say.
    fn current_did(&self, _external_id: &str) -> Option<String> {
        None
    }

    /// The DIDs the agent `external_id` signed with before.
    fn past_dids(&self, _external_id: &str) -> Vec<String> {
        Vec::new()
    }

    /// Whom a chat or a message of the past was with, also under a DID they have since retired.
    fn lookup_past(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        self.lookup_in_tenant(transport, external_id, tenant)
            .or_else(|| self.lookup(transport, &self.current_did(external_id)?))
    }

    /// What the family member saved whoever has this address as. It says nothing of trust.
    fn saved_as(&self, _transport: &str, _external_id: &str) -> Option<SavedAs> {
        None
    }

    /// Every record the directory holds.
    fn records(&self) -> Vec<FriendRecord>;

    /// The friend who owns the agent (see [`owner_of`]).
    fn owner(&self) -> Option<FriendRecord> {
        owner_of(self.records())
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
        let mut matches = self
            .matching_in_tenant(transport, external_id, tenant)
            .into_iter();
        let record = matches.next()?;
        matches.next().is_none().then_some(record)
    }

    fn records(&self) -> Vec<FriendRecord> {
        self.0.clone()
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

impl BundleFriends {
    /// Every readable record, in file-name order.
    fn read_all(&self) -> Vec<FriendRecord> {
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut entries: Vec<_> = dir.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        entries
            .into_iter()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .filter_map(|text| serde_json::from_str::<FriendRecord>(&text).ok())
            .collect()
    }
}

impl FriendDirectory for BundleFriends {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        let mut matches = self
            .matching_in_tenant(transport, external_id, tenant)
            .into_iter();
        let record = matches.next()?;
        matches.next().is_none().then_some(record)
    }

    fn current_did(&self, external_id: &str) -> Option<String> {
        ouro_sense_sdk::current_did(&self.dir, external_id)
    }

    fn past_dids(&self, external_id: &str) -> Vec<String> {
        ouro_sense_sdk::past_dids(&self.dir, external_id)
    }

    fn records(&self) -> Vec<FriendRecord> {
        self.read_all()
    }
}
