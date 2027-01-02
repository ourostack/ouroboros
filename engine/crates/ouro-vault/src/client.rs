//! The vault server's protocol: log in, read every item, write one. It answers as Bitwarden's
//! own command line does, for the accounts an agent's vault has.

use crate::crypto::{self, Key, MasterKeys};
use crate::error::{VaultError, VaultErrorKind};
use crate::local::{LocalStore, Secret};
use crate::unlock::{Address, login_slot};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use zeroize::Zeroizing;

/// 30 s: Claude 12-24, as long as `ouro`'s client gives one request; copied, not measured.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// A token this near its end is renewed instead of used.
const TOKEN_MARGIN_MS: i64 = 60_000;
/// How long a refused login is not tried again: `ouro`'s own waits, which keep one wrong secret
/// from using up the server's limit for every machine on the network.
const REFUSED_WAIT_MS: i64 = 5 * 60_000;
const BUSY_WAIT_MS: i64 = 60_000;

/// An account's personal API key: a second way to log in.
#[derive(Clone)]
pub struct ApiKey {
    pub id: String,
    pub secret: Secret,
}

/// The kinds of item read besides logins, and the fields Bitwarden keeps in each.
const KINDS: [(&str, &str); 2] = [
    ("card", "cardholderName brand number expMonth expYear code"),
    (
        "identity",
        "title firstName middleName lastName address1 address2 address3 city state postalCode country company email phone ssn username passportNumber licenseNumber",
    ),
];

/// One readable item. Items that aren't logins have no `login`.
pub struct Item {
    pub name: String,
    pub login: Option<Login>,
    /// A card's or identity's kind, and the fields it has.
    pub details: Option<(&'static str, Vec<(&'static str, Secret)>)>,
    /// The custom fields a person sees under the item, hidden ones included.
    pub fields: Vec<(String, Secret)>,
    pub notes: Option<Secret>,
    raw: Value,
}

#[derive(Default)]
pub struct Login {
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub uris: Vec<String>,
}

pub struct Items {
    pub all: Vec<Item>,
    /// How many could not be decrypted, so "no such item" may be wrong.
    pub unreadable: usize,
    /// The organizations the account belongs to: id and name.
    pub organizations: Vec<(String, String)>,
}

struct Session {
    token: Secret,
    expires_at: i64,
    user_key: Key,
}

pub struct Client {
    server: String,
    email: String,
    password: Secret,
    api_key: Option<ApiKey>,
    /// Where this machine's processes leave each other a login.
    logins: Option<LocalStore>,
    http: ureq::Agent,
    keys: Option<MasterKeys>,
    session: Option<Arc<Session>>,
    /// Off once the server refuses a token, until a login replaces it.
    trust_left_login: bool,
    refused: Option<(VaultError, i64)>,
}

struct Answer {
    status: u16,
    body: Value,
}

impl Answer {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A client is left whole by a holder that panicked: at worst it logs in again.
pub fn lock(client: &Mutex<Client>) -> std::sync::MutexGuard<'_, Client> {
    client.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// A field in whichever case the server wrote it.
fn field<'a>(source: &'a Value, name: &str) -> &'a Value {
    let found = source.as_object().and_then(|object| {
        let mut fields = object.iter();
        fields.find(|(key, _)| key.eq_ignore_ascii_case(name))
    });
    found.map_or(&Value::Null, |(_, value)| value)
}

fn text<'a>(source: &'a Value, name: &str) -> Option<&'a str> {
    field(source, name).as_str().filter(|t| !t.is_empty())
}

fn device_type() -> &'static str {
    if cfg!(windows) {
        "23"
    } else if cfg!(target_os = "macos") {
        "24"
    } else {
        "25"
    }
}

impl Client {
    pub fn new(
        server: &str,
        email: &str,
        password: &str,
        api_key: Option<ApiKey>,
        logins: Option<LocalStore>,
    ) -> Self {
        Self {
            server: server.trim_end_matches('/').into(),
            email: email.into(),
            password: Zeroizing::new(password.into()),
            api_key,
            logins,
            // A redirect would hand the login to whoever it names.
            http: ureq::AgentBuilder::new()
                .timeout(REQUEST_LIMIT)
                .redirects(0)
                .build(),
            keys: None,
            session: None,
            trust_left_login: true,
            refused: None,
        }
    }

    /// One client per account and secret in a process, so its users share a login.
    pub fn shared(at: &Address, password: &str, logins: Option<LocalStore>) -> Arc<Mutex<Self>> {
        let who = [&at.server, &at.email.to_lowercase(), password].join("\n");
        Self::kept(&who, || {
            Self::new(&at.server, &at.email, password, None, logins)
        })
    }

    /// The client kept for `who`, or the one `make` gives.
    pub fn kept(who: &str, make: impl FnOnce() -> Self) -> Arc<Mutex<Self>> {
        static CLIENTS: OnceLock<Mutex<HashMap<String, Arc<Mutex<Client>>>>> = OnceLock::new();
        let clients = CLIENTS.get_or_init(Mutex::default);
        let mut clients = clients.lock().unwrap_or_else(|e| e.into_inner());
        let client = clients.entry(crypto::sha256_hex(who));
        client
            .or_insert_with(|| Arc::new(Mutex::new(make())))
            .clone()
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    /// Every item the server has now: the account's own, or with an API key only what
    /// organizations share with it.
    pub fn items(&mut self) -> Result<Items, VaultError> {
        let (answer, session) = self.with_session(|client, session| {
            client.send("GET", "/api/sync?excludeDomains=true", Some(session), None)
        })?;
        if !answer.ok() {
            let what = format!("vault sync for {}", self.email);
            return Err(VaultError::status(&what, answer.status));
        }
        read_items(&answer.body, &session.user_key, self.api_key.is_some())
    }

    /// Who belongs to an organization, as the server lists them. Not every role may see that.
    pub fn members(&mut self, organization: &str) -> Result<Vec<Value>, VaultError> {
        let path = format!(
            "/api/organizations/{}/users/mini-details",
            encoded(organization)
        );
        let (answer, _) =
            self.with_session(|client, session| client.send("GET", &path, Some(session), None))?;
        let data = field(&answer.body, "data").as_array();
        let Some(data) = data.filter(|_| answer.ok()) else {
            return Err(VaultError::failed(format!("HTTP {}", answer.status)));
        };
        let member = |entry: &Value| {
            let mut member = Map::new();
            let email = text(entry, "email").unwrap_or_default();
            member.insert("email".into(), email.into());
            if let Some(name) = text(entry, "name") {
                member.insert("name".into(), name.into());
            }
            let membership = match field(entry, "status").as_i64() {
                Some(-1) => "revoked",
                Some(0) => "invited",
                Some(1) => "accepted, waiting to be confirmed",
                Some(2) => "confirmed",
                _ => "unknown",
            };
            member.insert("membership".into(), membership.into());
            Value::Object(member)
        };
        Ok(data.iter().map(member).collect())
    }

    /// Creates the login item `name`, or updates the one there, and reads it back. An update
    /// keeps what this doesn't set as the server has it, and the server refuses it if the item
    /// changed since it was read. Sent once: a lost answer never writes twice. Nothing is sent
    /// once `wanted` errs. Build the password from that same revision, so a shared record
    /// can't lose fields changed between a separate read and this update.
    pub fn save(
        &mut self,
        name: &str,
        username: &str,
        password: impl FnOnce(&Items) -> Result<Secret, VaultError>,
        notes: &str,
        replaces: &dyn Fn(&str) -> bool,
        wanted: &dyn Fn() -> Result<(), VaultError>,
    ) -> Result<(), VaultError> {
        wanted()?;
        let before = self.items()?;
        let password = password(&before)?;
        let old = before.all.iter().find(|item| item.name == name);
        let now = old.and_then(|item| item.login.as_ref()?.password.as_ref());
        if now.is_some_and(|now| !replaces(now)) {
            return Ok(());
        }
        let old = old.map_or(&Value::Null, |item| &item.raw);
        let what = if old.is_null() { "create" } else { "update" };
        let path = match text(old, "id") {
            Some(id) => format!("/api/ciphers/{}", encoded(id)),
            None => "/api/ciphers".into(),
        };
        let method = if old.is_null() { "POST" } else { "PUT" };
        let (answer, _) = self.with_session(|client, session| {
            wanted()?;
            let body = login_body(old, session, name, username, &password, notes)?;
            client.send(method, &path, Some(session), Some(&body))
        })?;
        let what = format!("vault {what} for {}", self.email);
        if !answer.ok() {
            return Err(VaultError::status(&what, answer.status));
        }
        let after = self.items()?;
        let kept = after.all.iter().find(|item| item.name == name);
        let kept = kept.is_some_and(|item| {
            let login = item.login.as_ref();
            login.and_then(|l| l.password.as_ref()) == Some(&password)
                && login.and_then(|l| l.username.as_deref()).unwrap_or("") == username
                && item.notes.as_deref().map_or("", String::as_str) == notes
        });
        if !kept {
            return Err(VaultError::failed(format!(
                "{what} was accepted, but reading {name} back gave something else"
            )));
        }
        Ok(())
    }

    /// Moves every item called `name` to the trash, where the vault's owner can still restore it.
    pub fn remove(&mut self, name: &str) -> Result<(), VaultError> {
        let items = self.items()?;
        crate::items::item_in(&items, name)?;
        for item in items.all.iter().filter(|item| item.name == name) {
            let id = text(&item.raw, "id").unwrap_or_default();
            let path = format!("/api/ciphers/{}/delete", encoded(id));
            let (answer, _) = self
                .with_session(|client, session| client.send("PUT", &path, Some(session), None))?;
            if !answer.ok() {
                let what = format!("vault delete for {}", self.email);
                return Err(VaultError::status(&what, answer.status));
            }
        }
        Ok(())
    }

    /// Asks with a login, once more with a new one if the server refuses the token.
    fn with_session(
        &mut self,
        ask: impl Fn(&Self, &Session) -> Result<Answer, VaultError>,
    ) -> Result<(Answer, Arc<Session>), VaultError> {
        let session = self.session()?;
        let answer = ask(self, &session)?;
        if answer.status != 401 {
            return Ok((answer, session));
        }
        self.session = None;
        self.keys = None;
        self.trust_left_login = false;
        let session = self.session()?;
        Ok((ask(self, &session)?, session))
    }

    fn session(&mut self) -> Result<Arc<Session>, VaultError> {
        if let Some(session) = &self.session
            && now_ms() < session.expires_at - TOKEN_MARGIN_MS
        {
            return Ok(session.clone());
        }
        if self.trust_left_login
            && let Some(session) = self.left_login()
        {
            let session = Arc::new(session);
            self.session = Some(session.clone());
            return Ok(session);
        }
        if let Some((why, until)) = &self.refused
            && now_ms() < *until
        {
            return Err(why.clone());
        }
        self.refused = None;
        let session = Arc::new(self.log_in()?);
        self.trust_left_login = true;
        self.session = Some(session.clone());
        Ok(session)
    }

    fn login_slot(&self) -> crate::local::Slot {
        let how = match self.api_key {
            Some(_) => "api-key",
            None => "password",
        };
        login_slot(&self.server, &self.email, how)
    }

    /// The login another process left, if it is fresh and this password opens it. A store that
    /// is closed to this process only means it makes its own.
    fn left_login(&mut self) -> Option<Session> {
        let left = self.logins.as_ref()?.read(&self.login_slot()).ok()??;
        let left: Value = serde_json::from_str(&left).ok()?;
        let expires_at = left["expiresAt"].as_f64()? as i64;
        if now_ms() >= expires_at - TOKEN_MARGIN_MS {
            return None;
        }
        let rounds = u32::try_from(left["kdfIterations"].as_u64()?).ok()?;
        if self.keys.as_ref().is_none_or(|k| k.iterations != rounds) {
            self.keys = crypto::master_keys(&self.password, &self.email, rounds);
        }
        let stretched = &self.keys.as_ref()?.stretched;
        let Ok(user_key) = crypto::open_key(left["protectedKey"].as_str()?, stretched) else {
            // Left with another password: the server says which is right.
            self.keys = None;
            return None;
        };
        Some(Session {
            token: Zeroizing::new(left["accessToken"].as_str()?.into()),
            expires_at,
            user_key,
        })
    }

    fn log_in(&mut self) -> Result<Session, VaultError> {
        if self.keys.is_none() {
            let rounds = self.iterations()?;
            self.keys = crypto::master_keys(&self.password, &self.email, rounds);
        }
        let Some(keys) = &self.keys else {
            return Err(VaultError::failed(
                "vault prelogin returned no iteration count",
            ));
        };
        let device = device_id(&self.email, &self.server, ouro_core::turn::local_host_id());
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        match &self.api_key {
            Some(key) => form
                .append_pair("grant_type", "client_credentials")
                .append_pair("scope", "api")
                .append_pair("client_id", &key.id)
                .append_pair("client_secret", &key.secret),
            None => form
                .append_pair("grant_type", "password")
                .append_pair("username", &self.email)
                .append_pair("password", &keys.login_hash)
                .append_pair("scope", "api offline_access")
                .append_pair("client_id", "cli"),
        };
        form.append_pair("deviceType", device_type())
            .append_pair("deviceIdentifier", &device)
            .append_pair("deviceName", "ouro");
        let form = Zeroizing::new(form.finish());
        let mut request = self
            .request("POST", "/identity/connect/token")
            .set("content-type", "application/x-www-form-urlencoded");
        if self.api_key.is_none() {
            request = request.set("auth-email", &URL_SAFE_NO_PAD.encode(&self.email));
        }
        let answer = self.answer("/identity/connect/token", request.send_string(&form))?;
        if !answer.ok() {
            let (why, wait) = self.login_refusal(&answer);
            if let Some(wait) = wait {
                self.refused = Some((why.clone(), now_ms() + wait));
            }
            return Err(why);
        }
        let (Some(token), Some(protected)) = (
            text(&answer.body, "access_token"),
            text(&answer.body, "key"),
        ) else {
            return Err(VaultError::failed(
                "vault login returned no access token or user key",
            ));
        };
        let user_key = crypto::open_key(protected, &keys.stretched).map_err(|e| {
            // A password login proves the password first; an API key's does not.
            if self.api_key.is_none() || e.kind == VaultErrorKind::Unsupported {
                return e;
            }
            VaultError::failed(format!(
                "vault login for {} succeeded with the API key, but the saved master password does not decrypt the account's key",
                self.email
            ))
        })?;
        let lasts = field(&answer.body, "expires_in").as_i64();
        let expires_at = now_ms() + lasts.filter(|s| *s > 0).unwrap_or(3600) * 1000;
        if let Some(store) = &self.logins {
            let left = Zeroizing::new(
                json!({
                    "accessToken": token,
                    "expiresAt": expires_at,
                    "protectedKey": protected,
                    "kdfIterations": keys.iterations,
                })
                .to_string(),
            );
            let _ = store.write(&self.login_slot(), &left);
        }
        Ok(Session {
            token: Zeroizing::new(token.into()),
            expires_at,
            user_key,
        })
    }

    /// Why a login was refused, and how long not to try it again.
    fn login_refusal(&self, answer: &Answer) -> (VaultError, Option<i64>) {
        let body = &answer.body;
        let two_step = ["twoFactorProviders", "twoFactorProviders2"];
        if two_step.iter().any(|name| !field(body, name).is_null()) {
            return (VaultError::unsupported("two-step login"), None);
        }
        let error = text(body, "error").unwrap_or_default();
        let message = text(field(body, "errorModel"), "message")
            .or_else(|| text(body, "error_description"))
            .unwrap_or(error)
            .to_lowercase();
        if message.contains("device") {
            return (VaultError::unsupported("new-device verification"), None);
        }
        let what = format!("vault login for {}", self.email);
        match answer.status {
            400 if self.api_key.is_some() && error == "invalid_client" => (
                VaultError::failed(format!(
                    "{what} failed: the saved API key (client_id and client_secret) was rejected"
                )),
                Some(REFUSED_WAIT_MS),
            ),
            400 if error == "invalid_grant"
                || message.contains("username or password is incorrect") =>
            {
                (
                    VaultError::new(
                        VaultErrorKind::WrongSecret,
                        format!("{what} failed: username or password is incorrect"),
                    ),
                    Some(REFUSED_WAIT_MS),
                )
            }
            429 => {
                let again = jiff::Timestamp::from_millisecond(now_ms() + BUSY_WAIT_MS);
                let again = again.map(|t| format!(". Try again after {t:.0}"));
                (
                    // Not a passing error: asking again at once would only use up more of it.
                    VaultError::failed(format!(
                        "the vault server's login limit is used up (HTTP 429), and every machine on this network shares it{}",
                        again.unwrap_or_default()
                    )),
                    Some(BUSY_WAIT_MS),
                )
            }
            400 => (VaultError::status(&what, 400), Some(REFUSED_WAIT_MS)),
            status => (VaultError::status(&what, status), None),
        }
    }

    fn iterations(&self) -> Result<u32, VaultError> {
        let body = json!({"email": self.email});
        let answer = self.send("POST", "/identity/accounts/prelogin", None, Some(&body))?;
        if !answer.ok() {
            let what = format!("vault prelogin for {}", self.email);
            return Err(VaultError::status(&what, answer.status));
        }
        if field(&answer.body, "kdf").as_i64() != Some(0) {
            return Err(VaultError::unsupported(
                "a password setting other than PBKDF2-SHA256",
            ));
        }
        let rounds = field(&answer.body, "kdfIterations").as_u64();
        rounds
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| VaultError::failed("vault prelogin returned no iteration count"))
    }

    fn request(&self, method: &str, path: &str) -> ureq::Request {
        self.http
            .request(method, &format!("{}{path}", self.server))
            .set("bitwarden-client-name", "cli")
            .set("bitwarden-client-version", "2026.3.0")
            .set("device-type", device_type())
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        session: Option<&Session>,
        body: Option<&Value>,
    ) -> Result<Answer, VaultError> {
        let mut request = self.request(method, path);
        if let Some(session) = session {
            let bearer = Zeroizing::new(format!("Bearer {}", *session.token));
            request = request.set("authorization", &bearer);
        }
        let sent = match body {
            Some(body) => request
                .set("content-type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        self.answer(path, sent)
    }

    fn answer(
        &self,
        path: &str,
        sent: Result<ureq::Response, ureq::Error>,
    ) -> Result<Answer, VaultError> {
        let path = path.split('?').next().unwrap_or_default();
        let lost = |why: String| {
            VaultError::new(
                VaultErrorKind::Passing,
                format!("vault request to {path} failed: {why}"),
            )
        };
        let response = match sent {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(e)) => return Err(lost(e.kind().to_string())),
        };
        let status = response.status();
        let mut body = Zeroizing::new(Vec::new());
        std::io::Read::read_to_end(&mut response.into_reader(), &mut body)
            .map_err(|e| lost(e.kind().to_string()))?;
        let body = serde_json::from_slice(&body).unwrap_or_default();
        Ok(Answer { status, body })
    }
}

/// One stable device per account and machine, so the server sees no new one at each start.
fn device_id(email: &str, server: &str, host: &str) -> String {
    let email = email.to_lowercase();
    let hex = crypto::sha256_hex(&format!("ouro-native-vault\n{email}\n{server}\n{host}"));
    format!(
        "{}-{}-4{}-8{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

/// An id as one part of a path.
fn encoded(id: &str) -> String {
    url::form_urlencoded::byte_serialize(id.as_bytes()).collect()
}

fn opened(value: &Value, name: &str, key: &Key) -> Result<Option<Secret>, VaultError> {
    let Some(sealed) = text(value, name) else {
        return Ok(None);
    };
    let open = crypto::open(sealed, key)?;
    Ok(Some(Zeroizing::new(
        String::from_utf8_lossy(&open).into_owned(),
    )))
}

fn read_items(sync: &Value, user_key: &Key, shared: bool) -> Result<Items, VaultError> {
    let Some(ciphers) = field(sync, "ciphers").as_array() else {
        return Err(VaultError::failed("vault sync returned no item list"));
    };
    let profile = field(sync, "profile");
    let listed = field(profile, "organizations").as_array();
    let listed = listed.map_or(&[][..], Vec::as_slice);
    let keys = if shared {
        organization_keys(profile, listed, user_key)?
    } else {
        HashMap::new()
    };
    let mut items = Items {
        all: Vec::new(),
        unreadable: 0,
        organizations: listed
            .iter()
            .filter_map(|o| Some((text(o, "id")?.into(), text(o, "name").unwrap_or("").into())))
            .collect(),
    };
    for cipher in ciphers {
        let key = match (shared, text(cipher, "organizationId")) {
            (true, Some(id)) => keys.get(id),
            (false, None) => Some(user_key),
            _ => None,
        };
        let Some(key) = key.filter(|_| field(cipher, "deletedDate").is_null()) else {
            continue;
        };
        match read_item(cipher, key, shared) {
            Ok(item) => items.all.push(item),
            Err(e) if e.kind == VaultErrorKind::Unsupported => return Err(e),
            Err(_) => items.unreadable += 1,
        }
    }
    Ok(items)
}

fn organization_keys(
    profile: &Value,
    listed: &[Value],
    user_key: &Key,
) -> Result<HashMap<String, Key>, VaultError> {
    if listed.is_empty() {
        return Ok(HashMap::new());
    }
    let private = text(profile, "privateKey").ok_or_else(|| {
        VaultError::failed("vault sync returned organizations but no private key")
    })?;
    let private = crypto::open(private, user_key)?;
    let mut keys = HashMap::new();
    for organization in listed {
        if let (Some(id), Some(key)) = (text(organization, "id"), text(organization, "key")) {
            keys.insert(id.into(), crypto::unwrap_organization_key(key, &private)?);
        }
    }
    Ok(keys)
}

/// The key an item's own fields are under: its own, or the one above it.
fn item_key(cipher: &Value, above: &Key) -> Result<Key, VaultError> {
    match text(cipher, "key") {
        Some(own) => crypto::open_key(own, above),
        None => Ok(above.clone()),
    }
}

/// Cards, identities and custom fields are opened only when `shared`: an agent's own vault has no use for them.
fn read_item(cipher: &Value, above: &Key, shared: bool) -> Result<Item, VaultError> {
    let key = item_key(cipher, above)?;
    let login = field(cipher, "login");
    let login = if login.is_object() {
        let mut uris = Vec::new();
        for entry in field(login, "uris").as_array().into_iter().flatten() {
            uris.extend(opened(entry, "uri", &key)?.map(|uri| uri.to_string()));
        }
        Some(Login {
            username: opened(login, "username", &key)?.map(|name| name.to_string()),
            password: opened(login, "password", &key)?,
            uris,
        })
    } else {
        None
    };
    let mut details = None;
    for (kind, names) in KINDS {
        let held = field(cipher, kind);
        if shared && held.is_object() {
            let mut fields = Vec::new();
            for name in names.split(' ') {
                fields.extend(opened(held, name, &key)?.map(|value| (name, value)));
            }
            details = Some((kind, fields));
        }
    }
    let mut fields = Vec::new();
    for entry in field(cipher, "fields").as_array().into_iter().flatten() {
        if shared && let Some(name) = opened(entry, "name", &key)? {
            let value = opened(entry, "value", &key)?.unwrap_or_default();
            fields.push((name.to_string(), value));
        }
    }
    Ok(Item {
        name: opened(cipher, "name", &key)?.map_or(String::new(), |name| name.to_string()),
        login,
        details,
        fields,
        notes: opened(cipher, "notes", &key)?,
        raw: cipher.clone(),
    })
}

/// What to send for the login item `name`: the fields given, and the rest of `old` as it is.
fn login_body(
    old: &Value,
    session: &Session,
    name: &str,
    username: &str,
    password: &str,
    notes: &str,
) -> Result<Value, VaultError> {
    let user = token_user(&session.token)
        .ok_or_else(|| VaultError::unsupported("an access token that names no user"))?;
    let key = item_key(old, &session.user_key)?;
    let seal = |text: &str| crypto::seal(text.as_bytes(), &key);
    let mut login = field(old, "login").as_object().cloned().unwrap_or_default();
    // A website a person gave the item is how their password manager finds it.
    let had = login
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("uris"));
    let had = had.and_then(|(_, uris)| uris.as_array().filter(|uris| !uris.is_empty()));
    let uris = match had {
        Some(uris) => json!(uris),
        None => json!([{"uri": seal(&format!("https://{name}"))?, "match": null}]),
    };
    for (field, value) in [
        ("username", json!(seal(username)?)),
        ("password", json!(seal(password)?)),
        ("uris", uris),
    ] {
        login.retain(|key, _| !key.eq_ignore_ascii_case(field));
        login.insert(field.into(), value);
    }
    let mut body = json!({
        "folderId": null,
        "favorite": false,
        "reprompt": 0,
        "fields": null,
        "passwordHistory": null,
    });
    if !old.is_null() {
        for (name, value) in body.as_object_mut().into_iter().flatten() {
            *value = field(old, name).clone();
        }
    }
    body["type"] = json!(1);
    body["organizationId"] = Value::Null;
    body["key"] = json!(text(old, "key"));
    body["name"] = json!(seal(name)?);
    body["notes"] = match notes {
        "" => Value::Null,
        notes => json!(seal(notes)?),
    };
    body["login"] = Value::Object(login);
    body["encryptedFor"] = json!(user);
    body["lastKnownRevisionDate"] = json!(text(old, "revisionDate"));
    Ok(body)
}

/// The user's id in an access token.
fn token_user(token: &str) -> Option<String> {
    let claims = token.split('.').nth(1)?.trim_end_matches('=');
    let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    text(&claims, "sub").map(str::to_owned)
}
