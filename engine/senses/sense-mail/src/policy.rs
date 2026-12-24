//! The autonomy policy file, in the canonical `ouro-work-substrate` record shape. It is checked
//! when the sense starts: a policy that could never apply would otherwise be skipped without a
//! word, so it fails loudly instead.

use crate::contract::{MailAutonomyPolicy, MailConfigError, normalize_mail_address};
use serde_json::Value;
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
