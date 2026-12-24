//! `shared_login`: the logins, cards and identities the agent's people share with it in Bitwarden, read with the
//! account in the agent's own vault.

use ouro_core::{CancelToken, Effect, ToolContext, ToolDescriptor, Trust};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "shared_login",
        "Read the logins, payment cards and identities (names, addresses) your people share with you in Bitwarden. Leave `login` out to list them, without secrets, with the organization they are in and its members. Give `login` to get that one: a login with its password, to sign in yourself; a card with its number, expiry and code, to pay only for what its person asked you to buy; an identity with its fields. Never repeat a password, card or ID number in a message, note or file. When a command needs it, keep it out of this conversation: pipe `~/.ouro-cli/bin/ouro vault shared-login --agent <you> --item <name> | jq -r .password` (a card has `.number`, `.expMonth`, `.expYear`, `.code`; for only an identity's address, `jq '{firstName, lastName, address1, address2, city, state, postalCode, country}'` leaves its ID numbers out) into the command (a token this tool hides as `[REDACTED]` gets through that way too). Read-only. Family trust.",
        json!({
            "type": "object",
            "properties": {
                "login": {"type": "string", "description": "The name of a login, card or identity, or a login's site as a host or URL (`github.com`)."}
            }
        }),
    )
    .with_effect(Effect::Read, false)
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
            };
            run(dir.path(), &json!({}), &ctx, &CancelToken::new()).unwrap_err()
        };
        assert!(try_as(Trust::Friend).contains("needs Family trust"));
        assert!(try_as(Trust::Family).contains("has no vault"));
    }
}
