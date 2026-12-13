//! What a key that relays the owner's commands may do (`#1692` ask 2).
//!
//! v1's `principal_commands` grant let one DID send any command with the owner's authority. A
//! [`DelegatedCommandScope`] instead names the actions it allows, expires, and can be bound to
//! one session. Some actions are never delegable, whatever a scope lists: a relayed command
//! must not restart, delete, re-grant or run arbitrary code.

use serde::{Deserialize, Serialize};

/// Words that make an action never delegable. An action name is split on anything that is not
/// a letter or digit, and if any part is one of these words the action is refused: so
/// `daemon_restart`, `delete-bundle` and `grant.rotate` are all refused, and `status_check` is
/// not.
pub const NEVER_DELEGABLE_VERBS: &[&str] = &[
    "restart",
    "reboot",
    "shutdown",
    "kill",
    "delete",
    "remove",
    "erase",
    "wipe",
    "purge",
    "destroy",
    "uninstall",
    "reset",
    "grant",
    "revoke",
    "rotate",
    "exec",
    "shell",
    "sudo",
];

/// A narrowed, expiring delegation grant, in place of an unbounded `principal_commands` grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DelegatedCommandScope {
    pub grantee_did: String,
    pub allowed_actions: Vec<String>,
    #[serde(default)]
    pub denied_actions: Vec<String>,
    pub expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// An action name as it is compared: trimmed and lower-cased.
fn normalized(action: &str) -> String {
    action.trim().to_ascii_lowercase()
}

/// True when any word of `action` is in [`NEVER_DELEGABLE_VERBS`].
fn never_delegable(action: &str) -> bool {
    action
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| NEVER_DELEGABLE_VERBS.contains(&word))
}

impl DelegatedCommandScope {
    /// Whether `grantee_did` may run `action` at `now_ms`, in `session_id` when the scope is
    /// bound to one. Checked in order: the DID, expiry, session, wildcards (an empty action, or
    /// `*` anywhere in the action or the allowed list, is refused so an unbounded grant cannot
    /// come back), the denied list, the never-delegable words, then the allowed list. Action
    /// names are compared trimmed and lower-cased.
    pub fn permits(
        &self,
        grantee_did: &str,
        action: &str,
        session_id: Option<&str>,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        if self.grantee_did != grantee_did {
            return Err("grantee_did_mismatch");
        }
        if self.expires_at_ms <= now_ms {
            return Err("delegation_grant_expired");
        }
        if let Some(bound_session) = self.session_id.as_deref()
            && session_id != Some(bound_session)
        {
            return Err("delegation_session_mismatch");
        }
        let act = normalized(action);
        if act.is_empty() || act.contains('*') {
            return Err("wildcard_delegation_forbidden");
        }
        if self.allowed_actions.iter().any(|a| a.contains('*')) {
            return Err("wildcard_delegation_forbidden");
        }
        if self.denied_actions.iter().any(|d| normalized(d) == act) {
            return Err("action_explicitly_denied");
        }
        if never_delegable(&act) {
            return Err("action_never_delegable");
        }
        if !self.allowed_actions.iter().any(|a| normalized(a) == act) {
            return Err("action_not_in_delegated_scope");
        }
        Ok(())
    }
}
