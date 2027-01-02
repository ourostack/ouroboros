//! `vault item set` and `vault config set`: one value into the agent's vault. Each asks for the
//! value only once it knows the vault can be opened here, and the server is asked to replace just
//! the revision that was read, so a change made elsewhere meanwhile is never lost.

use super::records::{Wiped, revision, runtime_record};
use super::{AGENT_CONFIG, Agent, Done, field_name, item_name, machine_id, usage};
use crate::ax::{OutcomeBuilder, TOOL_NAME};
use crate::secret_input::{self, NotAsked, Secret};
use crate::{Parsed, Usage, flag, has, many};
use ouro_vault::{AgentVault, UnlockHere, VaultError};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::io::{IsTerminal, Read};
use zeroize::Zeroizing;

type Failed = Box<OutcomeBuilder>;

/// What `ouro` stamps its records with.
fn now() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

impl Agent<'_> {
    /// The vault, once it is known that this machine has an unlock for it.
    fn vault_to_write(&self) -> Result<AgentVault, Failed> {
        let vault = self.vault()?;
        match vault.unlock_here() {
            UnlockHere::Saved(_) => Ok(vault),
            // Asking for an item says why, in the words every command uses.
            _ => match vault.contents() {
                Ok(_) => Ok(vault),
                Err(e) => Err(self.cannot_read(&e)),
            },
        }
    }

    pub(super) fn not_asked(&self, why: &NotAsked, instead: &str) -> Failed {
        match why {
            NotAsked::NoTerminal => self.needs_person(
                "needs_terminal",
                "no person is at a terminal here to type it unseen",
                instead.into(),
            ),
            NotAsked::Stopped => self.needs_person(
                "stopped",
                "the question wasn't answered, so nothing was saved",
                "run it again when you have the value".into(),
            ),
            NotAsked::Unusable => self.needs_person(
                "unusable_input",
                "a key was pressed that can't be in the value, such as an arrow or Tab, so nothing was saved",
                "run it again and type or paste the value on one line".into(),
            ),
        }
    }

    fn not_saved(&self, e: &VaultError, check: &str) -> Failed {
        let mut failed = self.cannot_read(e);
        if let Some(error) = failed
            .error
            .as_mut()
            .filter(|e| e.code == "vault_read_failed")
        {
            error.code = "vault_write_failed".into();
            error.problem = format!("the value may not be saved: {e}");
            error.fix = Some(format!(
                "see what the vault has with `{TOOL_NAME} vault {check}`, then run this again"
            ));
        }
        failed
    }
}

/// Why people's own items can't be kept at `item`, when a program manages it.
fn managed(item: &str) -> Option<&'static str> {
    if item.starts_with("providers/") {
        return Some("sign in with `ouro auth` instead");
    }
    if item == "runtime/copies-key" || item.starts_with("runtime/a2a-keys/") {
        return Some("the agent saves its own keys there; leave it to the agent");
    }
    if item.starts_with("runtime/senses/") {
        return Some(
            "each channel saves its settings there; set it up with `ouro connect` instead",
        );
    }
    let parts: Vec<&str> = item.split('/').collect();
    matches!(
        parts[..],
        ["runtime", "config"] | ["runtime", "machines", _, "config"]
    )
    .then_some("change it with `vault config set` instead")
}

/// `vault item set`'s flags, read whole before anything is asked.
struct NewItem {
    item: String,
    secret_fields: Vec<String>,
    public_fields: Map<String, Value>,
    note: Option<String>,
    piped: bool,
}

fn new_item(p: &Parsed) -> Result<NewItem, Usage> {
    let mut secret_fields: Vec<String> = match flag(p, "template") {
        Some(_) => vec!["apiKey".into(), "secretApiKey".into()],
        None => Vec::new(),
    };
    let named = many(p, "secret-field");
    for field in &named {
        let field = field_name(p, field)?;
        if !secret_fields.contains(&field) {
            secret_fields.push(field);
        }
    }
    let mut public_fields = Map::new();
    for given in many(p, "public-field") {
        let pair = given.trim().split_once('=').filter(|(_, v)| !v.is_empty());
        let (name, value) =
            pair.ok_or_else(|| usage(p, "--public-field", "a public field is <name>=<value>"))?;
        public_fields.insert(field_name(p, name)?, value.into());
    }
    if secret_fields.is_empty() {
        return Err(usage(
            p,
            "--secret-field",
            "it needs at least one --secret-field or a --template",
        ));
    }
    let piped = has(p, "secret-stdin");
    if piped
        && (flag(p, "template").is_some()
            || named.len() != 1
            || public_fields.contains_key(&secret_fields[0]))
    {
        return Err(usage(
            p,
            "--secret-stdin",
            "it takes one --secret-field, which is no public field, and no --template",
        ));
    }
    Ok(NewItem {
        item: item_name(p)?,
        secret_fields,
        public_fields,
        note: flag(p, "note").map(str::to_owned),
        piped,
    })
}

pub(super) fn item_set(p: &Parsed, agent: &Agent, stdin: &mut dyn Read) -> Result<Done, Usage> {
    let new = new_item(p)?;
    if new.piped && std::io::stdin().is_terminal() {
        return Err(usage(
            p,
            "--secret-stdin",
            "its input is a terminal; pipe the secret in, or leave the flag out to type it unseen",
        ));
    }
    Ok(save_item(agent, new, stdin))
}

fn save_item(agent: &Agent, new: NewItem, stdin: &mut dyn Read) -> Done {
    let (name, item) = (&agent.name, &new.item);
    if let Some(instead) = managed(item) {
        return Err(agent.failed(
            "vault_item_reserved",
            format!("{item} is kept by Ouro itself, so nothing was changed"),
            instead.into(),
        ));
    }
    let vault = agent.vault_to_write()?;
    let mut record = Wiped(json!({
        "schemaVersion": 1,
        "updatedAt": now(),
        "publicFields": new.public_fields,
        "secretFields": {},
    }));
    for field in &new.secret_fields {
        let value = if new.piped {
            secret_input::from_pipe("--secret-stdin", stdin).map_err(|why| {
                agent.failed(
                    "unusable_input",
                    why,
                    "pipe only the secret, at most 64 KiB of text".into(),
                )
            })?
        } else {
            let asked = secret_input::ask_unseen(&format!("Secret field {field} for {item}: "));
            let asked = asked.map_err(|why| {
                agent.not_asked(
                    &why,
                    "pipe it in with one `--secret-field <name>` and `--secret-stdin`, or run this in a terminal",
                )
            })?;
            Zeroizing::new(asked.trim().to_owned())
        };
        if value.is_empty() {
            return Err(agent.needs_person(
                "unusable_input",
                format!("secret field {field} can't be blank, so nothing was saved"),
                "run it again with a value".into(),
            ));
        }
        record["secretFields"][field] = json!(*value);
    }
    let text = Zeroizing::new(record.to_string());
    let notes = new.note.as_deref().unwrap_or_default();
    vault
        .change_item(item, "", notes, move |_| Ok(text))
        .map_err(|e| {
            let check = format!(
                "item status --item {}",
                ouro_core::ouro_cli::shell_word(item)
            );
            agent.not_saved(&e, &check)
        })?;
    let mut public: Vec<String> = new.public_fields.keys().cloned().collect();
    let mut secret = new.secret_fields;
    super::records::sort(&mut public);
    super::records::sort(&mut secret);
    let lines = [
        format!("stored ordinary vault item for {name}"),
        format!("item: vault:{name}:{item}"),
        format!("public fields: {}", super::listed(&public, "none")),
        format!("secret fields: {}", secret.join(", ")),
        format!(
            "notes: {}",
            if new.note.is_some() {
                "present"
            } else {
                "absent"
            }
        ),
        "secret values were not printed".into(),
    ];
    let data = json!({
        "agent": name, "item": item, "publicFields": public, "secretFields": secret,
        "notes": new.note.is_some(),
    });
    let summary = format!("saved {item} in {name}'s vault and read it back");
    Ok(agent.said("vault item set", summary, &lines, data))
}

/// The path in the settings that `key`, such as `bluebubbles.password`, names.
fn key_path(p: &Parsed) -> Result<Vec<&str>, Usage> {
    let key = flag(p, "key").unwrap_or_default();
    let parts: Vec<&str> = key
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let plain = |part: &&str| {
        part.starts_with(|c: char| c.is_ascii_alphabetic())
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            && !matches!(*part, "prototype" | "constructor")
    };
    // A mistyped word alone could replace a whole section with one value.
    if parts.len() < 2 || !parts.iter().all(plain) {
        return Err(usage(
            p,
            "--key",
            "a setting's key is a dotted path of plain words, such as bluebubbles.password",
        ));
    }
    Ok(parts)
}

/// Whether the setting called `name` is one to keep unseen.
fn is_secret(name: &str) -> bool {
    let name = name.to_lowercase();
    ["password", "secret", "token", "key"]
        .iter()
        .any(|end| name.ends_with(end))
}

pub(super) fn config_set(p: &Parsed, agent: &Agent, stdin: &mut dyn Read) -> Result<Done, Usage> {
    let path = key_path(p)?;
    let secret = path.last().is_some_and(|name| is_secret(name));
    let (value, file) = (flag(p, "value"), flag(p, "value-file"));
    if value.is_some() && file.is_some() {
        return Err(usage(
            p,
            "--value",
            "it takes --value or --value-file, not both",
        ));
    }
    if value.is_some() && secret {
        return Err(usage(
            p,
            "--value",
            "other programs on this machine can read what is typed in a command, and this setting is a secret; pipe it in with --value-file /dev/stdin, or leave the flag out to type it unseen",
        ));
    }
    let given = value.map(|value| Zeroizing::new(value.to_owned()));
    Ok(save_setting(
        agent,
        &path,
        flag(p, "scope"),
        given,
        file,
        stdin,
    ))
}

fn save_setting(
    agent: &Agent,
    path: &[&str],
    scope: Option<&str>,
    given: Option<Secret>,
    file: Option<&str>,
    stdin: &mut dyn Read,
) -> Done {
    let (name, key) = (&agent.name, path.join("."));
    let vault = agent.vault_to_write()?;
    let machine = scope == Some("machine");
    let item = match machine {
        true => format!("runtime/machines/{}/config", machine_id(agent)?),
        false => AGENT_CONFIG.into(),
    };
    let value = match (given, file) {
        (Some(value), _) => value,
        (None, Some(file)) => {
            secret_input::from_file("--value-file", file, stdin).map_err(|why| {
                agent.failed(
                    "unusable_input",
                    why,
                    "give a file with only the value, or `/dev/stdin` to pipe it".into(),
                )
            })?
        }
        (None, None) => {
            let question = format!("Value for {key}: ");
            let asked = match path.last().is_some_and(|name| is_secret(name)) {
                true => secret_input::ask_unseen(&question),
                false => secret_input::ask(&question).map(Zeroizing::new),
            };
            asked.map_err(|why| {
                agent.not_asked(
                    &why,
                    "pipe it in with `--value-file /dev/stdin`, or run this in a terminal",
                )
            })?
        }
    };
    if value.is_empty() {
        return Err(agent.needs_person(
            "unusable_input",
            "the value can't be blank, so nothing was saved",
            "run it again with a value".into(),
        ));
    }
    let (username, notes) = match machine {
        true => (
            item.as_str(),
            "Ouro machine-local runtime credentials for senses attached to one machine. Portable runtime credentials live in runtime/config.",
        ),
        false => (
            AGENT_CONFIG,
            "Ouro runtime credentials for senses and integrations. Provider credentials live in providers/* items.",
        ),
    };
    let stored = RefCell::new(String::new());
    let change = |held: Option<&str>| {
        let mut record = match held {
            None => Wiped(json!({"schemaVersion": 1, "kind": "runtime-config", "config": {}})),
            Some(text) => runtime_record(text, &item).map_err(VaultError::failed)?,
        };
        record["updatedAt"] = json!(now());
        set(&mut record["config"], path, &value);
        *stored.borrow_mut() = revision(&record);
        Ok(Zeroizing::new(record.to_string()))
    };
    vault
        .change_item(&item, username, notes, change)
        .map_err(|e| agent.not_saved(&e, "config status"))?;
    let revision = stored.take();
    let place = match machine {
        true => "this machine's vault runtime config item",
        false => "the agent vault runtime/config item",
    };
    let mut lines = vec![
        format!("stored {key} for {name} in {place}"),
        format!("runtime credentials: {revision}"),
        format!("item: vault:{name}:{item}"),
        "value was not printed".into(),
    ];
    lines.extend(agent.reader_note());
    let data = json!({"agent": name, "item": item, "key": key, "revision": revision});
    let summary = format!("saved {key} in {name}'s vault and read it back");
    Ok(agent.said("vault config set", summary, &lines, data))
}

/// Puts `value` at `path` in `settings`. Something that isn't a section, where the path needs one,
/// makes way for it.
fn set(settings: &mut Value, path: &[&str], value: &str) {
    let Some((first, rest)) = path.split_first() else {
        *settings = value.into();
        return;
    };
    if !settings.is_object() {
        *settings = json!({});
    }
    set(&mut settings[*first], rest, value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ouro_keeps_itself_is_not_for_people_to_set() {
        for item in [
            "providers/azure",
            "runtime/copies-key",
            "runtime/a2a-keys/z6Mk",
            "runtime/senses/telegram",
            "runtime/config",
            "runtime/machines/m/config",
        ] {
            assert!(managed(item).is_some(), "{item}");
        }
        for item in ["travel/hotel", "ops/bitwarden/ada", "runtime-notes"] {
            assert!(managed(item).is_none(), "{item}");
        }
    }

    #[test]
    fn a_setting_goes_in_its_place_and_keeps_its_neighbours() {
        let mut settings = json!({"voice": {"a": "1"}, "odd": 2});
        set(&mut settings, &["voice", "b"], "2");
        set(&mut settings, &["odd", "deep", "c"], "3");
        let expected = json!({"voice": {"a": "1", "b": "2"}, "odd": {"deep": {"c": "3"}}});
        assert_eq!(settings, expected);
    }

    #[test]
    fn secret_settings_are_known_by_their_name() {
        for name in ["password", "botToken", "API_KEY", "apiKey", "clientSecret"] {
            assert!(is_secret(name), "{name}");
        }
        assert!(!is_secret("whisperCliPath"));
    }
}
