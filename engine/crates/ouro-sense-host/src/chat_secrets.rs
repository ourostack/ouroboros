//! One custody operation for shaped ingress values and words the agent identifies as a secret.

use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, OsRng, random_hex};
use serde_json::json;

pub trait ChatSecretVault: std::fmt::Debug + Send + Sync {
    fn save(&self, item: &str, value: &str, cancel: &CancelToken) -> Result<(), String>;
    fn read(&self, item: &str, cancel: &CancelToken) -> Result<Option<String>, String>;
}

/// Reload only references this store wrote, once at startup; never list unrelated vault items.
pub fn restore(
    store: &ArcStore,
    redactor: &SecretRedactor,
    vault: Option<&dyn ChatSecretVault>,
    cancel: &CancelToken,
) -> Result<(), String> {
    let mut confirmed = Vec::new();
    for item in store.chat_secret_items().map_err(|e| e.to_string())? {
        let vault = vault.ok_or(
            "Chat-secret write protection could not be reloaded: the vault is unavailable. \
             Retry after the vault is available; previously hidden text is not a usable credential.",
        )?;
        let value = vault
            .read(&item, cancel)?
            .filter(|v| !v.is_empty())
            .ok_or("the vault did not return a referenced chat secret; restore is incomplete")?;
        redactor.add_vault_value(&value);
        store
            .register_chat_secret(&item, &value)
            .map_err(|e| e.to_string().replace(&value, "[secret]"))?;
        confirmed.push((item, value));
    }
    for (item, value) in confirmed {
        store
            .keep_chat_secret(&item, &value)
            .map_err(|e| e.to_string().replace(&value, "[secret]"))?;
    }
    Ok(())
}

pub fn keep(
    store: &ArcStore,
    redactor: &SecretRedactor,
    vault: Option<&dyn ChatSecretVault>,
    value: &str,
    cancel: &CancelToken,
) -> Result<String, String> {
    if value.is_empty() {
        return Err("`secret` is empty; pass exactly the words that are the secret".into());
    }
    let vault = vault.ok_or(
        "The vault is unavailable. I haven't hidden the only copy; it is still usable here. \
         Retry `keep_secret` when the vault is available.",
    )?;
    let item = format!("chat-secrets/{}", random_hex(&OsRng, 16));
    let failed = |why: String| {
        format!(
            "The vault save could not be confirmed: {}. The original is still usable here. \
             Retry `keep_secret` when the vault is available.",
            why.replace(value, "[secret]")
        )
    };
    vault.save(&item, value, cancel).map_err(&failed)?;
    match vault.read(&item, cancel).map_err(&failed)? {
        Some(saved) if saved == value => {}
        _ => return Err(failed("the vault did not return the saved value".into())),
    }
    redactor.add_vault_value(value);
    if let Err(error) = store.keep_chat_secret(&item, value) {
        return Ok(json!({
            "saved": true,
            "hidden": false,
            "item": item,
            "note": format!(
                "Saved in the vault, but local cleanup is incomplete: {}. \
                 Retry `keep_secret`; do not say it is hidden. Your own chat app still shows it.",
                error.to_string().replace(value, "[secret]")
            ),
        })
        .to_string());
    }
    Ok(json!({
        "saved": true,
        "hidden": true,
        "item": item,
        "note": "Saved in the vault and hidden in my stored chat and derived text. Your own chat app still shows it.",
        "use": "The original remains usable in this turn; use the vault item in later turns.",
    })
    .to_string())
}
