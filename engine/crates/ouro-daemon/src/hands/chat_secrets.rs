//! The vault adapter and the one door for a secret whose words only the agent can identify.

use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, Effect, ToolContext, ToolDescriptor, Trust};
use ouro_sense_host::chat_secrets::ChatSecretVault;
use ouro_vault::AgentVault;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
struct Vault(AgentVault);

// The #6108 worker, 2027-01-01: match the host's existing 30-second vault probe budget,
// so a unavailable vault cannot hold ingress indefinitely. This is a provisional budget.
const VAULT_WAIT: Duration = Duration::from_secs(30);

impl ChatSecretVault for Vault {
    fn save(&self, item: &str, value: &str, cancel: &CancelToken) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("the turn was cancelled before saving".into());
        }
        let (item, value) = (item.to_owned(), value.to_owned());
        self.0
            .within(VAULT_WAIT, move |vault| {
                vault.save_chat_secret(&item, &value)
            })
            .map_err(|e| e.to_string())
    }

    fn read(&self, item: &str, cancel: &CancelToken) -> Result<Option<String>, String> {
        if cancel.is_cancelled() {
            return Err("the turn was cancelled before reading".into());
        }
        let item = item.to_owned();
        self.0
            .within(VAULT_WAIT, move |vault| {
                Ok(vault.item(&item)?.map(|item| item.password.to_string()))
            })
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn vault(bundle: &Path) -> Option<Arc<dyn ChatSecretVault>> {
    AgentVault::of(bundle).map(|vault| Arc::new(Vault(vault)) as Arc<dyn ChatSecretVault>)
}

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "keep_secret",
        "Save exactly the words a person gave you as a password or key, then hide their stored copies only after the vault confirms it. Known key shapes are saved at chat ingress without a model. For a password with no known shape, pass `secret` once, including words read from a quote or image. Do not mark order numbers, commits or ordinary long strings. Give `item` instead to use a saved secret in a later turn; keep it out of replies, notes and files. Tell the person briefly what the result says, including that their own chat app still shows the original. Family trust.",
        json!({
            "type": "object",
            "properties": {
                "secret": {"type": "string", "description": "Exactly the secret, not its surrounding sentence. Mutually exclusive with item."},
                "item": {"type": "string", "description": "The chat-secrets/ vault reference from an earlier save. Mutually exclusive with secret."}
            },
            "additionalProperties": false,
            "oneOf": [{"required":["secret"]},{"required":["item"]}]
        }),
    )
    .with_effect(Effect::Write, false)
}

pub(super) fn run(
    bundle: &Path,
    store: Option<&ArcStore>,
    redactor: &SecretRedactor,
    host: Option<&ouro_sense_host::host::Host>,
    input: &Value,
    ctx: &ToolContext,
    cancel: &CancelToken,
) -> Result<String, String> {
    if ctx.trust < Trust::Family {
        return Err(
            "`keep_secret` needs Family trust; a stranger cannot change stored conversations"
                .into(),
        );
    }

    let fields = input
        .as_object()
        .ok_or("pass an object with exactly `secret` or `item`")?;
    if fields.len() != 1
        || !fields
            .iter()
            .all(|(key, value)| matches!(key.as_str(), "secret" | "item") && value.is_string())
    {
        return Err("pass exactly one string field: `secret`, or `item`".into());
    }
    let store = store.ok_or("the store is unavailable; retry `keep_secret` when it is open")?;
    let vault = match host {
        Some(host) => host.chat_secret_vault(),
        None => vault(bundle),
    };
    match (input["secret"].as_str(), input["item"].as_str()) {
        (Some(secret), None) => {
            ouro_sense_host::chat_secrets::keep(store, redactor, vault.as_deref(), secret, cancel)
        }
        (None, Some(item)) if item.starts_with("chat-secrets/") => {
            let vault = vault
                .ok_or("the vault is unavailable; retry `keep_secret` when it is available")?;
            let secret = vault
                .read(item, cancel)?
                .ok_or("the vault has no such item; check the reference from the saved chat")?;
            redactor.add_vault_value(&secret);
            let (hidden, note) = match store.keep_chat_secret(item, &secret) {
                Ok(()) => (
                    true,
                    "Use this only for what the person asked; do not repeat it.".to_owned(),
                ),
                Err(error) => (
                    false,
                    format!(
                        "The vault item is usable, but local cleanup is incomplete: {}. \
                     Do not say it is hidden. Retry `keep_secret`; use the value only for the person's task.",
                        error.to_string().replace(&secret, "[secret]"),
                    ),
                ),
            };
            Ok(json!({"item":item,"secret":secret,"hidden":hidden,"note":note}).to_string())
        }
        _ => Err("pass either exactly `secret`, or one `chat-secrets/` reference in `item`".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_or_untrusted_calls_cannot_begin_custody() {
        let mut ctx = ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "synthetic".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let redactor = SecretRedactor::new();
        for input in [
            json!(null),
            json!({}),
            json!({"secret":"synthetic","item":1}),
            json!({"secret":"synthetic","other":true}),
            json!({"secret":"synthetic","item":"chat-secrets/synthetic"}),
        ] {
            assert!(
                run(
                    Path::new("synthetic"),
                    None,
                    &redactor,
                    None,
                    &input,
                    &ctx,
                    &CancelToken::new()
                )
                .unwrap_err()
                .starts_with("pass")
            );
        }
        ctx.trust = Trust::Acquaintance;
        assert!(
            run(
                Path::new("synthetic"),
                None,
                &redactor,
                None,
                &json!({"secret":"synthetic"}),
                &ctx,
                &CancelToken::new()
            )
            .unwrap_err()
            .contains("Family trust")
        );
    }
}
