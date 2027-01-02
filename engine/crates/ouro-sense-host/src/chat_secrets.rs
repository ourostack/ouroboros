//! One custody operation for shaped ingress values and words the agent identifies as a secret.

use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, OsRng, random_hex};
use serde_json::json;

pub trait ChatSecretVault: std::fmt::Debug + Send + Sync {
    fn save(&self, item: &str, value: &str, cancel: &CancelToken) -> Result<(), String>;
    fn read(&self, item: &str, cancel: &CancelToken) -> Result<Option<String>, String>;
}

/// Loads the values of the references this store wrote, never other vault items, then hides what
/// was stored while they weren't loaded. One the vault can't give doesn't keep the rest out.
pub fn restore(
    store: &ArcStore,
    redactor: &SecretRedactor,
    vault: Option<&dyn ChatSecretVault>,
    cancel: &CancelToken,
) -> Result<(), Unrestored> {
    let failed = |e: ouro_arc::ArcError| Unrestored::Cleanup(e.to_string());
    let items = store.chat_secret_items().map_err(failed)?;
    if items.is_empty() {
        return Ok(());
    }
    let (mut unanswered, mut gone) = (None, None);
    let known = store.loaded_chat_items();
    for item in items {
        if known.contains(&item) {
            continue;
        }
        let read = match vault {
            Some(vault) => vault.read(&item, cancel),
            None => Err("this agent has no vault here".into()),
        };
        match read {
            Ok(Some(value)) if !value.is_empty() => {
                redactor.add_vault_value(&value);
                store.register_chat_secret(&item, &value).map_err(failed)?;
            }
            Ok(_) => {
                gone.get_or_insert(item);
            }
            Err(why) => {
                unanswered.get_or_insert(why);
            }
        }
    }
    if !store.loaded_chat_items().is_empty() {
        store.recheck_chat_secrets().map_err(|e| {
            let why = e.to_string();
            Unrestored::Cleanup(store.hide_chat_text(&why).unwrap_or_default())
        })?;
    }
    match (unanswered, gone) {
        (Some(why), _) => Err(Unrestored::Vault(why)),
        (None, Some(item)) => Err(Unrestored::Gone(item)),
        (None, None) => Ok(()),
    }
}

/// Why [`restore`] isn't done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unrestored {
    /// The vault didn't answer for every value; worth asking again.
    Vault(String),
    /// The vault answered, and has no value for this item any more.
    Gone(String),
    /// A stored copy couldn't be hidden.
    Cleanup(String),
}

impl std::fmt::Display for Unrestored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vault(why) => write!(
                f,
                "Secrets saved from chats couldn't be read from the vault ({why}). Until they \
                 are, a new copy of one is stored as it came; I hide it once the vault answers."
            ),
            Self::Gone(item) => write!(
                f,
                "The vault no longer has {item}, a secret saved from a chat. What I hid of it \
                 can't be read back, and a new copy of it would be stored as it came."
            ),
            Self::Cleanup(why) => write!(
                f,
                "A stored copy of a secret saved from a chat couldn't be hidden: {why}. I try again later."
            ),
        }
    }
}

/// Saves `value` in the vault and returns its item. From then on new text is stored without it,
/// and [`restore`] hides what is stored already. One saved before keeps its item.
pub fn save(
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
    if let Some(item) = store.chat_secret_item(value)
        && store
            .chat_secret_items()
            .is_ok_and(|items| items.contains(&item))
        && vault
            .read(&item, cancel)
            .is_ok_and(|saved| saved.as_deref() == Some(value))
    {
        return Ok(item);
    }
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
    store.refer_to_chat_secret(&item, value).map_err(|e| {
        format!(
            "The value is in the vault as {item}, but this store couldn't note it: {}. \
             Retry `keep_secret`; do not say it is hidden.",
            e.to_string().replace(value, "[secret]")
        )
    })?;
    Ok(item)
}

/// Saves `value` and hides every stored copy of it before it answers.
pub fn keep(
    store: &ArcStore,
    redactor: &SecretRedactor,
    vault: Option<&dyn ChatSecretVault>,
    value: &str,
    cancel: &CancelToken,
) -> Result<String, String> {
    let item = save(store, redactor, vault, value, cancel)?;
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
