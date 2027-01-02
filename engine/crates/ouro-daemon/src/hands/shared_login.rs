//! `shared_login`: the logins, cards and identities the agent's people share with it in Bitwarden, read with the
//! account in the agent's own vault.

use ouro_core::{CancelToken, Effect, ToolContext, ToolDescriptor, Trust};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "shared_login",
        "Read the logins, payment cards and identities (such as an address) your people share with you in Bitwarden. Leave `login` out to list them, without secrets, with who shares them. Give `login` to get one with its password or fields. Pay only for what the card's person asked you to buy. Never repeat a secret in a message, note or file. When a command needs one, keep it out of this chat: pipe `~/.ouro-cli/bin/ouro vault shared-login --agent <you> --item <name> | jq -r .password` (or `.number`, `.code`, `.address1`) into it; a token shown as `[REDACTED]` gets through too. Read-only. Family trust.",
        json!({
            "type": "object",
            "properties": {
                "login": {"type": "string", "description": "The name of a login, card or identity, or a login's site as a host or URL (`github.com`)."}
            }
        }),
    )
    .with_effect(Effect::Read, false)
    .needing(Trust::Family)
}

pub(super) fn run(
    bundle: &Path,
    input: &Value,
    ctx: &ToolContext,
    cancel: &CancelToken,
) -> Result<String, String> {
    if ctx.trust < Trust::Family {
        return Err(format!(
            "`shared_login` needs Family trust; effective trust is {:?}",
            ctx.trust
        ));
    }
    let vault = ouro_vault::AgentVault::of(bundle).ok_or(
        "this agent has no vault, so it has no Bitwarden account to read shared logins with",
    )?;
    let login = input["login"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok(vault.until(&|| cancel.is_cancelled(), move |v| v.shared_login(&login))?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_family_may_ask_and_an_agent_without_a_vault_is_told_so() {
        let dir = tempfile::tempdir().unwrap();
        let try_as = |trust| {
            let ctx = ToolContext {
                bundle_id: String::new(),
                session_id: "cli".into(),
                trust,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            };
            run(dir.path(), &json!({}), &ctx, &CancelToken::new()).unwrap_err()
        };
        assert!(try_as(Trust::Friend).contains("needs Family trust"));
        assert!(try_as(Trust::Family).contains("has no vault"));
    }
}
