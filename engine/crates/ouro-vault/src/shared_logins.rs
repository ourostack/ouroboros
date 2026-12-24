//! The logins an agent's people share with it. They move a login into a collection of an
//! organization the agent's own Bitwarden account belongs to. Two items of the agent's vault name
//! that account; only what an organization shares is read, never the account's own items.

use crate::AgentVault;
use crate::client::{ApiKey, Client, Item, Items, Login, lock};
use crate::crypto::sha256_hex;
use crate::error::{VaultError, VaultErrorKind};
use crate::items::item_in;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

impl AgentVault {
    /// With an empty `login`, every shared login without its password, and who shares them. Else
    /// the one login of that name, or for that site, with its password. As JSON.
    pub fn shared_login(&self, login: &str) -> Result<String, VaultError> {
        let login = login.trim();
        let couldnt = |e: VaultError| match e.kind {
            VaultErrorKind::NotSetUp => e,
            kind => VaultError::new(kind, format!("Shared logins couldn't be read: {e}")),
        };
        let client = self.sharing_account().map_err(couldnt)?;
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
        let logins: Vec<_> = logins(items).map(|(i, l)| summary(i, l)).collect();
        let client = lock(client);
        let account = client.email();
        let next = match logins.is_empty() {
            true => nothing_shared(account),
            false => "Ask again with a login's name or host to get its password.".into(),
        };
        Ok(pretty(&json!({
            "account": account,
            "organizations": organizations,
            "logins": logins,
            "next": next,
        })))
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

fn logins(items: &Items) -> impl Iterator<Item = (&Item, &Login)> {
    let all = items.all.iter();
    all.filter_map(|item| Some((item, item.login.as_ref()?)))
}

/// A login as shown without its secrets.
fn summary(item: &Item, login: &Login) -> Value {
    let mut said = json!({"name": item.name, "hosts": hosts(login)});
    if let Some(username) = &login.username {
        said["username"] = json!(username);
    }
    said
}

/// What tells two logins called the same apart: `GitHub (octo-person)`.
fn label(item: &Item, login: &Login) -> String {
    match &login.username {
        Some(username) => format!("{} ({username})", item.name),
        None => item.name.clone(),
    }
}

fn nothing_shared(account: &str) -> String {
    format!(
        "Nothing is shared with {account} yet. A person shares a login by moving it from their Bitwarden into a collection of an organization {account} belongs to."
    )
}

fn pretty(said: &Value) -> String {
    serde_json::to_string_pretty(said).unwrap_or_default()
}

fn find(items: &Items, asked: &str, account: &str) -> Result<String, VaultError> {
    let wanted = asked.to_lowercase();
    let mut found: Vec<_> = logins(items)
        .filter(|(item, login)| {
            let names = [item.name.trim().to_owned(), label(item, login)];
            names.iter().any(|name| name.to_lowercase() == wanted)
        })
        .collect();
    if found.is_empty()
        && let Some(host) = host_of(&wanted)
    {
        let under = format!(".{host}");
        let here = |h: &String| *h == host || h.ends_with(&under);
        found = logins(items)
            .filter(|(_, login)| hosts(login).iter().any(here))
            .collect();
    }
    if let [(item, login)] = found[..] {
        let mut said = summary(item, login);
        for (name, secret) in [("password", &login.password), ("notes", &item.notes)] {
            if let Some(secret) = secret {
                said[name] = json!(**secret);
            }
        }
        return Ok(pretty(&said));
    }
    if !found.is_empty() {
        let names = found.iter().map(|(i, l)| json!(label(i, l)).to_string());
        return Err(VaultError::failed(format!(
            "{} shared logins match \"{asked}\": {}. Ask again with one exact name.",
            found.len(),
            names.collect::<Vec<_>>().join(", ")
        )));
    }
    let shared: Vec<_> = logins(items)
        .map(|(item, login)| {
            let name = json!(item.name);
            match hosts(login).join(", ").as_str() {
                "" => name.to_string(),
                hosts => format!("{name} ({hosts})"),
            }
        })
        .collect();
    let hint = match shared.is_empty() {
        true => nothing_shared(account),
        false => format!(
            "Shared with {account}: {}. If the one you need isn't there, ask the person to share that password.",
            shared.join(", ")
        ),
    };
    Err(VaultError::failed(format!(
        "No shared login matches \"{asked}\". {hint}"
    )))
}
