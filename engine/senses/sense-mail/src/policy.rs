//! Sender and autonomy policy files, in the canonical `ouro-work-substrate` record shapes.
//! They are checked when the sense starts: a policy that could never apply would otherwise be
//! skipped without a word, so it fails loudly instead.

use crate::contract::{
    MailAutonomyPolicy, MailConfigError, MailSenderPolicyRecord, SenderPolicyMatchKind,
    normalize_mail_address,
};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

fn invalid(path: &Path, detail: impl std::fmt::Display) -> MailConfigError {
    MailConfigError::Invalid(format!("{}: {detail}", path.display()))
}

fn read_json(path: &Path, what: &str) -> Result<Value, MailConfigError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| invalid(path, format!("cannot read {what} file: {}", e.kind())))?;
    serde_json::from_str(&text)
        .map_err(|e| invalid(path, format!("{what} file is not valid JSON: {e}")))
}

/// Loads sender policies for `agent_id`: a JSON array of records, or `{"policies": [...]}`.
pub fn load_sender_policies(
    path: &Path,
    agent_id: &str,
) -> Result<Vec<MailSenderPolicyRecord>, MailConfigError> {
    let value = read_json(path, "sender policies")?;
    let list = match value {
        Value::Object(mut map) => map.remove("policies").ok_or_else(|| {
            invalid(
                path,
                "expected a list of sender policies or {\"policies\": [...]}",
            )
        })?,
        other => other,
    };
    let policies: Vec<MailSenderPolicyRecord> =
        serde_json::from_value(list).map_err(|e| invalid(path, format!("sender policy: {e}")))?;
    let mut ids = HashSet::new();
    for p in &policies {
        let id = &p.policy_id;
        if !ids.insert(id.as_str()) {
            return Err(invalid(path, format!("sender policy `{id}` appears twice")));
        }
        if p.agent_id != agent_id {
            return Err(invalid(
                path,
                format!(
                    "sender policy `{id}` is for agent `{}`, but this mail sense serves `{agent_id}`",
                    p.agent_id
                ),
            ));
        }
        let scope_ok = matches!(p.scope.as_str(), "all" | "native" | "delegated")
            || p.scope
                .strip_prefix("source:")
                .is_some_and(|s| !s.is_empty());
        if !scope_ok {
            return Err(invalid(
                path,
                format!(
                    "sender policy `{id}` has scope `{}`; use all, native, delegated or source:<name>",
                    p.scope
                ),
            ));
        }
        let value = p.matcher.value.trim();
        let match_ok = match p.matcher.kind {
            SenderPolicyMatchKind::Email => normalize_mail_address(value).is_ok(),
            SenderPolicyMatchKind::Domain => {
                let domain = value.trim_start_matches('@');
                domain.contains('.') && !domain.chars().any(|c| c.is_whitespace() || c == '@')
            }
            SenderPolicyMatchKind::Source => !value.is_empty(),
            // Placement is decided per sender, before any thread is known.
            SenderPolicyMatchKind::Thread => false,
        };
        if !match_ok {
            return Err(invalid(
                path,
                format!(
                    "sender policy `{id}` matches {:?} `{value}`, which can never match a sender",
                    p.matcher.kind
                ),
            ));
        }
    }
    Ok(policies)
}

/// Loads the autonomous-send policy for `agent_id`'s own `mailbox`.
pub fn load_autonomy_policy(
    path: &Path,
    agent_id: &str,
    mailbox: &str,
) -> Result<MailAutonomyPolicy, MailConfigError> {
    let value = read_json(path, "autonomy policy")?;
    let policy: MailAutonomyPolicy = serde_json::from_value(value)
        .map_err(|e| invalid(path, format!("autonomy policy: {e}")))?;
    if policy.agent_id != agent_id {
        return Err(invalid(
            path,
            format!(
                "autonomy policy `{}` is for agent `{}`, but this mail sense serves `{agent_id}`",
                policy.policy_id, policy.agent_id
            ),
        ));
    }
    let own = normalize_mail_address(mailbox).ok();
    if own.is_none() || normalize_mail_address(&policy.mailbox_address).ok() != own {
        return Err(invalid(
            path,
            format!(
                "autonomy policy `{}` is for mailbox `{}`, but this mail sense sends from `{mailbox}`",
                policy.policy_id, policy.mailbox_address
            ),
        ));
    }
    if let Some(bad) = policy
        .allowed_recipients
        .iter()
        .find(|r| normalize_mail_address(r).is_err())
    {
        return Err(invalid(
            path,
            format!(
                "autonomy policy `{}` allows `{bad}`, which is not an email address",
                policy.policy_id
            ),
        ));
    }
    Ok(policy)
}
