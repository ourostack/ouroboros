//! Friend adapter. The record shape is schema-compatible with the bundle's `friends/` files
//! (`ouro-friends`); the host only reads identity and trust from it.

use ouro_core::exec::Trust;
use ouro_core::friend_files::read_friends;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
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

fn is_email(id: &str) -> bool {
    let plain = |s: &str| !s.is_empty() && !s.contains([':', ';', '/', '@']);
    !id.contains(char::is_whitespace)
        && (id.split_once('@')).is_some_and(|(who, at)| plain(who) && plain(at) && at.contains('.'))
}

fn is_guid(id: &str) -> bool {
    id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
}

impl ExternalId {
    /// Whether this looks like one person's or agent's id. friends' `upsert_group` puts a group
    /// chat's own id, which can be any text, on everyone in it, and nothing marks it as a group's.
    fn is_one_persons(&self) -> bool {
        let id = self.external_id.trim();
        let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
        match self.provider.as_str() {
            "teams" | "aad" => id.starts_with("29:") || is_guid(id),
            "mail" | "email" | "email-address" => is_email(id),
            "a2a" | "a2a-agent" => ["did:", "https://", "http://"]
                .iter()
                .any(|start| id.starts_with(start)),
            // Telegram gives groups negative ids.
            "telegram" | "telegram-user" => digits,
            "imessage" | "imessage-handle" | "bluebubbles" | "voice" | "voice_pstn" | "pstn"
            | "phone" => digits || normalize_phone_handle(id).is_some() || is_email(id),
            _ => false,
        }
    }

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

/// The one of `records` that `claims` a sender. Several can, since a sync brings in whole files:
/// then it is the one with the lowest access, and it has none if any of them was shut out.
fn claimant(
    records: impl IntoIterator<Item = FriendRecord>,
    claims: impl Fn(&FriendRecord) -> bool,
) -> Option<FriendRecord> {
    let mut found: Vec<_> = records.into_iter().filter(claims).collect();
    let shared = found.len() > 1;
    found.sort_by_key(|f| (!f.revoked(), f.trust_level));
    let mut lowest = found.into_iter().next()?;
    if shared && lowest.revoked() {
        lowest.trust_level = Trust::Stranger;
    }
    Some(lowest)
}

/// Who among `friends` a message from this sender counts as, as [`FriendDirectory::lookup`] has it.
pub fn sender_among(
    friends: &[FriendRecord],
    transport: &str,
    external_id: &str,
) -> Option<FriendRecord> {
    claimant(friends.iter().cloned(), |f| {
        (f.external_ids.iter()).any(|e| e.matches(transport, external_id, None))
    })
}

/// The channels a sender is looked up on.
const CHANNELS: [&str; 7] = [
    "teams",
    "imessage",
    "mail",
    "a2a",
    "telegram",
    "voice",
    "voice_pstn",
];

/// Where a caller's number is looked up.
const CALLER: [&str; 3] = ["voice", "voice_pstn", "imessage"];

/// The kinds of id with which `a` and `b` both claim one sender. A group chat they are both in is
/// none.
pub fn shared_senders(a: &FriendRecord, b: &FriendRecord) -> BTreeSet<String> {
    let matches = |id: &ExternalId, channel: &str, other: &ExternalId| {
        id.matches(channel, &other.external_id, other.tenant_id.as_deref())
    };
    let mut kinds = BTreeSet::new();
    for (from, to) in [(a, b), (b, a)] {
        for id in &from.external_ids {
            if !id.is_one_persons() {
                continue;
            }
            for channel in CHANNELS {
                let calls = matches!(channel, "voice" | "voice_pstn");
                let also: &[&str] = if calls { &CALLER } else { &[] };
                if matches(id, channel, id)
                    && (to.external_ids.iter())
                        .any(|e| matches(e, channel, id) || also.iter().any(|c| matches(e, c, id)))
                {
                    kinds.insert(if calls { "voice" } else { channel }.to_string());
                }
            }
        }
    }
    kinds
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
        claimant(self.0.iter().cloned(), |f| {
            f.external_ids
                .iter()
                .any(|e| e.matches(transport, external_id, tenant))
        })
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
        read_friends(&self.dir)
            .into_iter()
            .filter_map(|(_, record)| serde_json::from_value(record.ok()?).ok())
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
        claimant(self.read_all(), |record| {
            record
                .external_ids
                .iter()
                .any(|e| e.matches(transport, external_id, tenant))
        })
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
