//! The PSTN caller-ID trust ceiling a voice sense reports with every call: caller ID is
//! spoofable, so it never raises a caller above `Acquaintance`. The host is authoritative for
//! trust; tools and their gates are the mind's, not the sense's.

use serde::{Deserialize, Serialize};

/// Canonical 4-rung trust ladder mirrored for voice policy checks (the host remains authoritative
/// for friend lookup and transport ceilings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceTrustLevel {
    Stranger,
    Acquaintance,
    Friend,
    Family,
}

/// Hard upper bound for unauthenticated PSTN caller ID: caller ID alone can NEVER elevate a
/// phone call to `Friend` or `Family` trust.
pub const PSTN_CALLER_ID_MAX_TRUST: VoiceTrustLevel = VoiceTrustLevel::Acquaintance;
