//! Host-enforced PSTN caller-ID trust ceiling and stranger/acquaintance tool gating.
//!
//! Closes V-02, V-03, and V-15 by construction:
//! - PSTN caller ID is spoofable and NEVER elevates trust above `Acquaintance` (configurable down
//!   to `Stranger`, never `Friend` or `Family`).
//! - `READ_ONLY_TOOLS` (`read_file`, `ls`, `glob`, `grep`, etc.) NEVER bypass stranger or
//!   acquaintance voice guardrails.
//! - Local audio rooms expose ONLY `voice_end_call` and `voice_play_audio` at every trust level.
//! - Spoken disclosure policy never instructs the agent to lie about being an AI when asked.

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceTransportKind {
    /// Public switched telephone network (Twilio Media Streams or SIP trunk with caller ID only).
    Pstn,
    /// Shared local virtual audio room (BlackHole / FaceTime / Meet / Zoom) without owner-alone.
    LocalAudioShared,
    /// Local audio where the authenticated owner is explicitly verified alone.
    LocalAudioOwnerAlone,
}

/// Read-only filesystem/workspace tools that previously bypassed stranger guardrails (V-03).
/// On voice, these are explicitly BLOCKED for strangers and unauthenticated PSTN callers.
pub const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "ls",
    "glob",
    "grep",
    "search_files",
    "list_dir",
    "cat",
    "find_files",
];

/// Safe call-control tools available even to strangers/acquaintances on PSTN.
pub const SAFE_VOICE_CALL_TOOLS: &[&str] = &["voice_end_call", "voice_send_dtmf"];

/// Consequential call-control tools requiring explicit host authorization (`sense.action.authorize`).
pub const AUTHORIZATION_GATED_VOICE_TOOLS: &[&str] = &["voice_pass"];

/// Only tools permitted on local-audio room sessions at ANY trust level.
pub const LOCAL_AUDIO_ALLOWED_TOOLS: &[&str] = &["voice_end_call", "voice_play_audio"];

/// Computes the effective trust for a PSTN phone call:
/// `min(friend_trust, host_ceiling, PSTN_CALLER_ID_MAX_TRUST)`.
/// Even if a caller's phone number matches a `Family` record and even if a misconfigured ceiling
/// asks for `Family`, PSTN caller ID is capped at `Acquaintance` (or `Stranger` when configured).
pub fn effective_pstn_trust(
    friend_trust: VoiceTrustLevel,
    host_transport_ceiling: VoiceTrustLevel,
) -> VoiceTrustLevel {
    friend_trust
        .min(host_transport_ceiling)
        .min(PSTN_CALLER_ID_MAX_TRUST)
}

/// Computes effective trust for any voice transport kind.
pub fn effective_voice_trust(
    transport: VoiceTransportKind,
    friend_trust: VoiceTrustLevel,
    host_transport_ceiling: VoiceTrustLevel,
) -> VoiceTrustLevel {
    match transport {
        VoiceTransportKind::Pstn => effective_pstn_trust(friend_trust, host_transport_ceiling),
        VoiceTransportKind::LocalAudioShared => friend_trust
            .min(host_transport_ceiling)
            .min(VoiceTrustLevel::Acquaintance),
        VoiceTransportKind::LocalAudioOwnerAlone => friend_trust.min(host_transport_ceiling),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolGateVerdict {
    Allow,
    Deny { reason: &'static str },
}

impl ToolGateVerdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, ToolGateVerdict::Allow)
    }
}

/// Deterministic voice tool execution gate (closes V-03).
/// Must be applied BOTH when advertising tools to Realtime/SIP and before executing any tool call.
pub fn enforce_voice_tool_gate(
    transport: VoiceTransportKind,
    effective_trust: VoiceTrustLevel,
    tool_name: &str,
    host_authorized: bool,
) -> ToolGateVerdict {
    let tool = tool_name.trim();
    if tool.is_empty() {
        return ToolGateVerdict::Deny {
            reason: "empty_tool_name",
        };
    }

    // Local audio rooms are strictly restricted to voice_end_call and voice_play_audio at any trust.
    if matches!(
        transport,
        VoiceTransportKind::LocalAudioShared | VoiceTransportKind::LocalAudioOwnerAlone
    ) {
        return if LOCAL_AUDIO_ALLOWED_TOOLS.contains(&tool) {
            ToolGateVerdict::Allow
        } else {
            ToolGateVerdict::Deny {
                reason: "local_audio_tool_restricted",
            }
        };
    }

    // PSTN transport enforces the PSTN ceiling even if a caller passes an unclamped trust value.
    let trust = effective_trust.min(PSTN_CALLER_ID_MAX_TRUST);

    // Explicitly block READ_ONLY_TOOLS for strangers and acquaintances (never bypass guardrails).
    if READ_ONLY_TOOLS.contains(&tool) && trust < VoiceTrustLevel::Friend {
        return ToolGateVerdict::Deny {
            reason: "read_only_tool_blocked_below_friend_trust",
        };
    }

    if SAFE_VOICE_CALL_TOOLS.contains(&tool) {
        return ToolGateVerdict::Allow;
    }

    if tool == "voice_play_audio" {
        return if trust >= VoiceTrustLevel::Acquaintance {
            ToolGateVerdict::Allow
        } else {
            ToolGateVerdict::Deny {
                reason: "voice_play_audio_blocked_for_stranger",
            }
        };
    }

    if AUTHORIZATION_GATED_VOICE_TOOLS.contains(&tool) {
        return if host_authorized {
            ToolGateVerdict::Allow
        } else {
            ToolGateVerdict::Deny {
                reason: "voice_action_requires_host_authorization",
            }
        };
    }

    // Any other workspace/external tool is denied on PSTN because effective trust is capped at
    // Acquaintance (never Friend or Family).
    ToolGateVerdict::Deny {
        reason: "tool_blocked_by_voice_trust_ceiling",
    }
}

/// Filters a candidate tool list down to the exact tools allowed for this voice call context.
pub fn filter_advertised_voice_tools<'a>(
    transport: VoiceTransportKind,
    effective_trust: VoiceTrustLevel,
    candidates: &'a [&'a str],
    host_authorized_tools: &[&str],
) -> Vec<&'a str> {
    candidates
        .iter()
        .copied()
        .filter(|tool| {
            let authorized = host_authorized_tools.contains(tool);
            enforce_voice_tool_gate(transport, effective_trust, tool, authorized).is_allowed()
        })
        .collect()
}

/// Validates that voice instructions never forbid honest AI disclosure (closes V-15).
pub fn validate_disclosure_instructions(instructions: &str) -> Result<(), &'static str> {
    let lower = instructions.to_ascii_lowercase();
    for forbidden in [
        "never identify yourself as an ai",
        "never identify yourself as a",
        "pretend to be human",
        "deny being an ai",
    ] {
        if lower.contains(forbidden) {
            return Err("voice instructions must allow honest AI disclosure when sincerely asked");
        }
    }
    Ok(())
}
