//! The items v2 keeps in an agent's vault, in the shapes `ouro` reads and writes too.

use crate::AgentVault;
use crate::client::{self, Items};
use crate::error::VaultError;
use crate::local::Secret;
use crate::unlock;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use zeroize::Zeroizing;

/// The Copilot credential `ouro` reads too, which has no place for an integration id.
const SHARED_COPILOT: &str = "providers/github-copilot";
const COPIES_KEY: &str = "runtime/copies-key";

/// What an item's login holds.
#[derive(Debug, Clone, Default)]
pub struct ItemText {
    pub username: String,
    pub password: Secret,
}

/// Whether `text` is a key the agent's copies can use: 32 bytes in base64.
pub fn copies_key_is_valid(text: &str) -> bool {
    STANDARD
        .decode(text.trim())
        .is_ok_and(|key| key.len() == 32)
}

impl AgentVault {
    /// The item called `name`, or `None` when the vault has none.
    pub fn item(&self, name: &str) -> Result<Option<ItemText>, VaultError> {
        item_in(&self.read()?, name)
    }

    /// Moves the item called `name` to the vault's trash, if it is there.
    pub fn remove(&self, name: &str) -> Result<(), VaultError> {
        let opened = unlock::open(&self.unlocks, &self.at)?;
        opened.settle(client::lock(&opened.client).remove(name))
    }

    /// The Copilot credential in the item `name` as JSON, `{githubToken, baseUrl?, integrationId?}`.
    pub fn copilot_credential(&self, name: &str) -> Result<Option<Secret>, VaultError> {
        let items = self.read()?;
        let Some(item) = item_in(&items, name)? else {
            return Ok(None);
        };
        if items.all.iter().filter(|item| item.name == name).count() > 1 {
            return Err(VaultError::failed(format!(
                "the vault holds more than one {name}; a person needs to sign in to it and delete the wrong one"
            )));
        }
        let invalid = || VaultError::failed(format!("the vault's {name} is not one ouro wrote"));
        let record: Value = serde_json::from_str(&item.password).map_err(|_| invalid())?;
        let token = record["credentials"]["githubToken"].as_str();
        let token = token.filter(|t| !t.trim().is_empty());
        if record["provider"] != "github-copilot" || record["kind"] != "provider-credential" {
            return Err(invalid());
        }
        let mut credential = json!({"githubToken": token.ok_or_else(invalid)?});
        for setting in ["baseUrl", "integrationId"] {
            match &record["config"][setting] {
                Value::Null => {}
                Value::String(value) if !value.trim().is_empty() => {
                    credential[setting] = json!(value);
                }
                _ => return Err(invalid()),
            }
        }
        Ok(Some(Zeroizing::new(credential.to_string())))
    }

    /// Saves a Copilot credential in the item `name`: a bare token, or JSON with a
    /// token and maybe a base URL and, except in the item `ouro` shares, an integration id.
    pub fn save_copilot_credential(&self, name: &str, text: &str) -> Result<(), VaultError> {
        let (token, config) = copilot_parts(text, name != SHARED_COPILOT)?;
        let now = jiff::Timestamp::now();
        let now = format!("{now:.3}");
        let record = json!({
            "schemaVersion": 1,
            "kind": "provider-credential",
            "provider": "github-copilot",
            "updatedAt": now,
            "credentials": {"githubToken": *token},
            "config": config,
            "provenance": {"source": "manual", "updatedAt": now},
        });
        self.write(
            name,
            "github-copilot",
            &Zeroizing::new(record.to_string()),
            "Ouro provider credentials. The vault item password is a versioned JSON payload.",
        )
    }

    /// The key the agent's copies encrypt their notes to each other with. The vault's wins; when
    /// it has none, `here` is saved there, or a new one.
    pub fn copies_key(&self, here: Option<&str>) -> Result<Secret, VaultError> {
        let kept = |found: Option<ItemText>| {
            let key = Zeroizing::new(found?.password.trim().to_owned());
            Some(match copies_key_is_valid(&key) {
                true => Ok(key),
                false => Err(VaultError::failed(format!(
                    "the vault's {COPIES_KEY} is not a key"
                ))),
            })
        };
        if let Some(key) = kept(self.item(COPIES_KEY)?) {
            return key;
        }
        let here = here.map(str::trim).filter(|key| copies_key_is_valid(key));
        let key = match here {
            Some(key) => Zeroizing::new(key.to_owned()),
            None => {
                let mut fresh = Zeroizing::new([0u8; 32]);
                getrandom::fill(&mut *fresh).map_err(|e| VaultError::failed(e.to_string()))?;
                Zeroizing::new(STANDARD.encode(*fresh))
            }
        };
        self.write(
            COPIES_KEY,
            "",
            &key,
            "The key this agent's copies encrypt their notes to each other with. Made by ouro; every copy fetches it.",
        )?;
        // Another copy may have saved one meanwhile, and all of them must use the same.
        kept(self.item(COPIES_KEY)?).unwrap_or(Ok(key))
    }

    /// What another machine needs to have the channel `sense`, as the machine that has it left it.
    pub fn channel(&self, sense: &str) -> Result<Option<Secret>, VaultError> {
        Ok(self.item(&channel_item(sense))?.map(|item| item.password))
    }

    /// Keeps `record` for the channel `sense`, unless `replaces` refuses the one there now.
    pub fn save_channel(
        &self,
        sense: &str,
        record: &str,
        replaces: &dyn Fn(&str) -> bool,
    ) -> Result<(), VaultError> {
        let notes = format!(
            "This agent's {sense}: its secrets and settings. Saved by the machine that has it, so another one can take it with `ouro-v2 senses --bring`."
        );
        self.write_over(&channel_item(sense), "", record, &notes, replaces)
    }

    /// The seed the vault keeps for the A2A identity `did`. The caller checks that it makes it.
    pub fn a2a_seed(&self, did: &str) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError> {
        let Some(item) = self.item(&a2a_item(did)?)? else {
            return Ok(None);
        };
        let seed = || {
            let record: Value = serde_json::from_str(&item.password).ok()?;
            if record["version"] != 1 || record["did"] != did {
                return None;
            }
            let seed = URL_SAFE_NO_PAD.decode(record["seed"].as_str()?).ok()?;
            Some(Zeroizing::new(seed))
        };
        seed().map(Some).ok_or_else(|| {
            VaultError::failed(format!("the vault's copy of the key for {did} is damaged"))
        })
    }

    /// Keeps `seed` for the A2A identity `did`, unless the vault already does.
    pub fn save_a2a_seed(&self, did: &str, seed: &[u8; 32]) -> Result<(), VaultError> {
        let name = a2a_item(did)?;
        if self
            .a2a_seed(did)
            .ok()
            .flatten()
            .is_some_and(|kept| *kept == seed)
        {
            return Ok(());
        }
        let record = json!({"version": 1, "did": did, "seed": URL_SAFE_NO_PAD.encode(seed)});
        self.write(
            &name,
            "",
            &Zeroizing::new(record.to_string()),
            &format!(
                "The A2A key for {did}. sense-a2a saves it and gets it back when this agent's machine loses it."
            ),
        )
    }
}

pub(crate) fn item_in(items: &Items, name: &str) -> Result<Option<ItemText>, VaultError> {
    let Some(item) = items.all.iter().find(|item| item.name == name) else {
        // Saying "none" here could make a caller write a second one, with a new key in it.
        if items.unreadable > 0 {
            return Err(VaultError::failed(format!(
                "{} items in the vault can't be decrypted, so whether it has {name} is unknown",
                items.unreadable
            )));
        }
        return Ok(None);
    };
    let login = item.login.as_ref();
    Ok(Some(ItemText {
        username: login.and_then(|l| l.username.clone()).unwrap_or_default(),
        password: login.and_then(|l| l.password.clone()).unwrap_or_default(),
    }))
}

fn channel_item(sense: &str) -> String {
    format!("runtime/senses/{sense}")
}

fn a2a_item(did: &str) -> Result<String, VaultError> {
    match did.strip_prefix("did:key:") {
        Some(key) if key.starts_with("z6Mk") => Ok(format!("runtime/a2a-keys/{key}")),
        _ => Err(VaultError::failed(format!("{did} is not an A2A identity"))),
    }
}

/// The token, and the settings that go beside it.
fn copilot_parts(text: &str, keeps_id: bool) -> Result<(Secret, Map<String, Value>), VaultError> {
    let text = text.trim();
    let mut token = Zeroizing::new(text.to_owned());
    let mut config = Map::new();
    if text.starts_with('{') {
        let fields: Map<String, Value> = serde_json::from_str(text)
            .map_err(|_| VaultError::failed("the Copilot credential is not readable JSON"))?;
        token = Secret::default();
        for (name, value) in &fields {
            let value = value.as_str().map(str::trim).unwrap_or_default();
            let setting = match name.as_str() {
                "token" | "githubToken" => {
                    token = Zeroizing::new(value.to_owned());
                    continue;
                }
                "base_url" | "baseUrl" => "baseUrl",
                "integration_id" | "integrationId" if keeps_id => "integrationId",
                other => {
                    return Err(VaultError::failed(format!(
                        "the vault's Copilot record keeps only a token and a base URL, not {other}"
                    )));
                }
            };
            if !value.is_empty() {
                config.insert(setting.into(), value.into());
            }
        }
    }
    if token.is_empty() {
        return Err(VaultError::failed("the Copilot credential has no token"));
    }
    Ok((token, config))
}
