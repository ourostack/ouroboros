//! The logins, cards and identities an agent's people share with it. They move an item into a
//! collection of an organization the agent's own Bitwarden account belongs to. Two items of the agent's vault name
//! that account; only what an organization shares is read, never the account's own items.

use crate::AgentVault;
use crate::client::{ApiKey, Client, Item, Items, Login, lock};
use crate::crypto::sha256_hex;
use crate::error::{VaultError, VaultErrorKind};
use crate::items::item_in;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const ASK_AGAIN: &str =
    "Ask again with an item's name, or a login's host, to get its password or fields.";

/// The custom field on an agent's copy that says which agent and item it came from, so a person may
/// rename the copy. `ouro vault share` writes it.
const SOURCE_FIELD: &str = "Shared from";

impl AgentVault {
    /// With an empty `login`, every shared item without its secrets, and who shares them. Else the
    /// one item of that name, or login for that site, with all its fields. As JSON.
    pub fn shared_login(&self, login: &str) -> Result<String, VaultError> {
        let login = login.trim();
        let couldnt = |e: VaultError| match e.kind {
            VaultErrorKind::NotSetUp => e,
            kind => VaultError::new(kind, format!("Shared logins couldn't be read: {e}")),
        };
        let client = match self.sharing_account() {
            // With no account to share with, nothing is shared: that answers the list.
            Err(e)
                if e.kind == VaultErrorKind::NotSetUp
                    && login.is_empty()
                    && self.no_sharing_account()? =>
            {
                return Ok(pretty(&json!({
                    "account": null,
                    "organizations": [],
                    "items": [],
                    "next": format!("Nobody can share anything with you yet. {e}"),
                })));
            }
            client => client.map_err(couldnt)?,
        };
        let items = self
            .asking_again(&client, |client| client.items())
            .map_err(couldnt)?;
        if login.is_empty() {
            return self.list(&client, &items);
        }
        find(&items, login, lock(&client).email())
    }

    fn list(&self, client: &Mutex<Client>, items: &Items) -> Result<String, VaultError> {
        let mut organizations = Vec::new();
        for (id, name) in &items.organizations {
            let mut client = lock(client);
            self.wanted()?;
            let people = match client.members(id) {
                Ok(people) => Value::Array(people),
                Err(e) => json!(format!("couldn't be read: {e}")),
            };
            organizations.push(json!({"name": name, "people": people}));
        }
        let items: Vec<_> = shared(items).into_iter().map(|(_, said)| said).collect();
        let client = lock(client);
        let account = client.email();
        let next = match items.is_empty() {
            true => nothing_shared(account),
            false => ASK_AGAIN.into(),
        };
        Ok(pretty(&json!({
            "account": account,
            "organizations": organizations,
            "items": items,
            "next": next,
        })))
    }

    /// Whether neither item that names the account is there. With one of the two, an account may
    /// exist and hold what people shared.
    fn no_sharing_account(&self) -> Result<bool, VaultError> {
        let items = self.read()?;
        let account = format!("ops/bitwarden/{}", self.agent());
        Ok(item_in(&items, &account)?.is_none()
            && item_in(&items, &format!("{account}/api-key"))?.is_none())
    }

    fn sharing_account(&self) -> Result<Arc<Mutex<Client>>, VaultError> {
        let agent = self.agent();
        let account = format!("ops/bitwarden/{agent}");
        let api_key = format!("{account}/api-key");
        let items = self.read()?;
        let named = |name: &str| {
            let found = item_in(&items, name)?;
            Ok(found.filter(|item| !item.username.is_empty()))
        };
        let (login, key) = (named(&account)?, named(&api_key)?);
        let mut missing = Vec::new();
        for (found, name) in [(&login, &account), (&key, &api_key)] {
            if found.is_none() {
                missing.push(name.as_str());
            }
        }
        let (Some(login), Some(key)) = (login, key) else {
            return Err(VaultError::new(
                VaultErrorKind::NotSetUp,
                format!(
                    "Shared logins aren't set up for {agent}: its vault has no {}. Save {account} (username = the agent's own Bitwarden account email, password = its master password) and {api_key} (username = the account's API key client_id, user.<uuid>; password = its client_secret, from Bitwarden's Settings > Security > Keys).",
                    missing.join(" or ")
                ),
            ));
        };
        let who = [
            &self.bitwarden,
            agent,
            &login.username.to_lowercase(),
            &sha256_hex(&login.password),
            &key.username,
            &sha256_hex(&key.password),
        ];
        Ok(Client::kept(&who.join("\n"), || {
            let api_key = ApiKey {
                id: key.username.clone(),
                secret: key.password.clone(),
            };
            Client::new(
                &self.bitwarden,
                &login.username,
                &login.password,
                Some(api_key),
                self.unlocks.for_logins(&self.at),
            )
        }))
    }
}

/// The host of a URL or bare domain, without a leading `www.`.
fn host_of(text: &str) -> Option<String> {
    let url = match text.contains("://") {
        true => url::Url::parse(text),
        false => url::Url::parse(&format!("https://{text}")),
    };
    let host = url.ok()?.host_str()?.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    Some(host.to_owned()).filter(|h| !h.is_empty())
}

fn hosts(login: &Login) -> Vec<String> {
    let mut hosts = Vec::new();
    for host in login.uris.iter().filter_map(|uri| host_of(uri)) {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// The logins, cards and identities, each with what [`summary`] shows of it.
fn shared(items: &Items) -> Vec<(&Item, Value)> {
    let all = items.all.iter();
    all.filter_map(|item| Some((item, summary(item)?)))
        .collect()
}

/// An item as shown without its secrets, or `None` for a kind that isn't read.
fn summary(item: &Item) -> Option<Value> {
    if let Some(login) = &item.login {
        let mut said = json!({"name": item.name, "kind": "login", "hosts": hosts(login)});
        if let Some(username) = &login.username {
            said["username"] = json!(username);
        }
        return Some(said);
    }
    let (kind, fields) = item.details.as_ref()?;
    let mut said = json!({"name": item.name, "kind": kind});
    for (name, value) in fields {
        match *name {
            "brand" => said["brand"] = json!(**value),
            "number" => {
                let digits: String = value.chars().filter(char::is_ascii_digit).collect();
                // A card number has at least 12 digits. In a shorter one, four could be most of it.
                if digits.len() >= 12 {
                    said["last4"] = json!(digits[digits.len() - 4..]);
                }
            }
            _ => {}
        }
    }
    Some(said)
}

/// What tells two items called the same apart: a login's username, a card's brand and last 4
/// digits, or else the kind.
fn about(said: &Value) -> String {
    let part = |name: &str| said[name].as_str();
    if said["kind"] == "login" {
        return part("username").unwrap_or_default().into();
    }
    let card: Vec<_> = ["brand", "last4"].into_iter().filter_map(part).collect();
    match card.is_empty() {
        true => part("kind").unwrap_or_default().into(),
        false => card.join(" "),
    }
}

/// `GitHub (octo-person)`, `Groceries (Visa 1111)`, `Home (identity)`.
fn label(item: &Item, said: &Value) -> String {
    match about(said).as_str() {
        "" => item.name.clone(),
        about => format!("{} ({about})", item.name),
    }
}

fn nothing_shared(account: &str) -> String {
    format!(
        "Nothing is shared with {account} yet. A person shares a login, card or identity by moving it from their Bitwarden into a collection of an organization {account} belongs to."
    )
}

fn pretty(said: &Value) -> String {
    serde_json::to_string_pretty(said).unwrap_or_default()
}

fn find(items: &Items, asked: &str, account: &str) -> Result<String, VaultError> {
    let wanted = asked.to_lowercase();
    let shared = shared(items);
    let mut found: Vec<_> = shared
        .iter()
        .filter(|(item, said)| {
            let names = [item.name.trim().to_owned(), label(item, said)];
            let source = item.fields.iter().find(|(name, _)| name == SOURCE_FIELD);
            let source = source.map(|(_, value)| value.to_string());
            names
                .into_iter()
                .chain(source)
                .any(|name| name.to_lowercase() == wanted)
        })
        .collect();
    if found.is_empty()
        && let Some(host) = host_of(&wanted)
    {
        let under = format!(".{host}");
        let here = |h: &String| *h == host || h.ends_with(&under);
        let at = |item: &Item| {
            item.login
                .as_ref()
                .is_some_and(|l| hosts(l).iter().any(here))
        };
        found = shared.iter().filter(|(item, _)| at(item)).collect();
    }
    if let [(item, said)] = found[..] {
        let mut said = said.clone();
        let password = item.login.as_ref().and_then(|l| l.password.as_ref());
        let fields = item.details.iter().flat_map(|(_, fields)| fields);
        let secrets = [("password", password), ("notes", item.notes.as_ref())];
        let secrets = secrets.into_iter().filter_map(|(n, s)| Some((n, s?)));
        for (name, secret) in fields.map(|(n, s)| (*n, s)).chain(secrets) {
            said[name] = json!(**secret);
        }
        for (name, value) in &item.fields {
            if name != SOURCE_FIELD {
                said["fields"][name] = json!(**value);
            }
        }
        return Ok(pretty(&said));
    }
    if !found.is_empty() {
        let names = found.iter().map(|(i, s)| json!(label(i, s)).to_string());
        return Err(VaultError::failed(format!(
            "{} shared items match \"{asked}\": {}. Ask again with one exact name; if two are the same, ask the person to rename one, since only they can sign in to their Bitwarden.",
            found.len(),
            names.collect::<Vec<_>>().join(", ")
        )));
    }
    let names: Vec<_> = shared
        .iter()
        .map(|(item, said)| {
            let name = json!(item.name);
            let hosts = item.login.as_ref().map(|l| hosts(l).join(", "));
            match hosts.filter(|h| !h.is_empty()).unwrap_or(about(said)) {
                about if about.is_empty() => name.to_string(),
                about => format!("{name} ({about})"),
            }
        })
        .collect();
    let hint = match names.is_empty() {
        true => nothing_shared(account),
        false => format!(
            "Shared with {account}: {}. If the one you need isn't there, ask the person to share it: only they can sign in to their Bitwarden.",
            names.join(", ")
        ),
    };
    Err(VaultError::failed(format!(
        "No shared item matches \"{asked}\". {hint}"
    )))
}
