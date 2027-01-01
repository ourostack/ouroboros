//! A vault server on this machine, for tests here and in the crates that use an agent's vault. It
//! keeps items encrypted as a real server does and holds nothing after the test.
#![allow(
    clippy::expect_used,
    reason = "only tests use it, and a broken stand-in should stop them"
)]

use crate::crypto::{self, Key};
use crate::{Address, AgentVault, StoreKind, Unlocks};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use tiny_http::{Method, Response, Server};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
pub mod security;

/// The account's settings and what the server holds. Tests change it to make the server answer
/// differently.
pub struct Account {
    pub email: String,
    pub password: String,
    pub kdf: u8,
    pub iterations: u32,
    pub login_hash: String,
    pub protected_key: String,
    pub token: String,
    pub sync: Value,
    /// Answers given instead of the usual one, in order: a part of the path, a status, a body.
    pub instead: Vec<(&'static str, u16, Value)>,
    /// Every request so far, as `METHOD /path`.
    pub asked: Vec<String>,
    /// What another machine does between this one's read and its next save.
    pub before_save: Option<Elsewhere>,
    user_key: Option<Key>,
}

/// A change another machine makes to the account.
pub type Elsewhere = Box<dyn FnOnce(&mut Account) + Send>;

pub struct StandIn {
    pub url: String,
    account: Arc<Mutex<Account>>,
    server: Arc<Server>,
}

const USER_KEY: [u8; 64] = [5; 64];

fn token(count: usize) -> String {
    use base64::Engine;
    let claims = json!({"sub": "user-1", "count": count}).to_string();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    format!("e30.{claims}.x")
}

impl StandIn {
    /// An account of `email` with an empty vault.
    pub fn start(email: &str, password: &str) -> Self {
        let keys = crypto::master_keys(password, email, 10).expect("ten rounds");
        let user_key = Zeroizing::new(USER_KEY);
        Self::serve(Account {
            email: email.into(),
            password: password.into(),
            kdf: 0,
            iterations: 10,
            login_hash: keys.login_hash.to_string(),
            protected_key: crypto::seal(&USER_KEY, &keys.stretched).expect("sealed"),
            token: token(0),
            sync: json!({"profile": {"organizations": []}, "ciphers": []}),
            instead: Vec::new(),
            asked: Vec::new(),
            before_save: None,
            user_key: Some(user_key),
        })
    }

    /// An account another client wrote: `email`, `password`, `kdfIterations`, `loginHash`,
    /// `accessToken`, `protectedKey` and `sync`.
    pub fn holding(written: &Value) -> Self {
        let text = |name: &str| written[name].as_str().expect(name).to_owned();
        Self::serve(Account {
            email: text("email"),
            password: text("password"),
            kdf: 0,
            iterations: written["kdfIterations"].as_u64().expect("rounds") as u32,
            login_hash: text("loginHash"),
            protected_key: text("protectedKey"),
            token: text("accessToken"),
            sync: written["sync"].clone(),
            instead: Vec::new(),
            asked: Vec::new(),
            before_save: None,
            user_key: None,
        })
    }

    fn serve(account: Account) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").expect("a free port"));
        let url = format!("http://{}", server.server_addr());
        let account = Arc::new(Mutex::new(account));
        let (serving, held) = (server.clone(), account.clone());
        std::thread::spawn(move || {
            for mut request in serving.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let bearer = request.headers().iter().find_map(|h| {
                    let named = h.field.equiv("authorization");
                    named.then(|| h.value.as_str().trim_start_matches("Bearer ").to_owned())
                });
                let (method, path) = (request.method().clone(), request.url().to_owned());
                let (status, said) = {
                    let mut account = held.lock().unwrap_or_else(|e| e.into_inner());
                    account.answer(&method, &path, bearer.as_deref(), &body)
                };
                let reply = Response::from_string(said.to_string()).with_status_code(status);
                let _ = request.respond(reply);
            }
        });
        Self {
            url,
            account,
            server,
        }
    }

    pub fn account(&self) -> MutexGuard<'_, Account> {
        self.account.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many requests named `part` of a path.
    pub fn asked(&self, part: &str) -> usize {
        let account = self.account();
        account.asked.iter().filter(|a| a.contains(part)).count()
    }

    /// Puts a login item in the vault, as another machine would.
    pub fn put(&self, name: &str, username: &str, password: &str) {
        let seal = |text: &str| crypto::seal(text.as_bytes(), &Zeroizing::new(USER_KEY));
        let mut account = self.account();
        let ciphers = account.sync["ciphers"].as_array_mut().expect("a list");
        ciphers.push(json!({
            "id": format!("put-{}", ciphers.len()),
            "name": seal(name).expect("sealed"),
            "login": {
                "username": seal(username).expect("sealed"),
                "password": seal(password).expect("sealed"),
            },
        }));
    }

    /// The vault's own agent, opened with an unlock saved in a file under `home`.
    pub fn vault(&self, home: &Path, agent: &str) -> AgentVault {
        let (email, password) = {
            let account = self.account();
            (account.email.clone(), account.password.clone())
        };
        let unlocks = Unlocks::in_one_store(home.to_owned(), StoreKind::PlaintextFile);
        let at = Address::new(agent, Some(&self.url), &email);
        unlocks.save(&at, &password).expect("saved");
        AgentVault::at(unlocks, at)
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

impl Account {
    fn answer(
        &mut self,
        method: &Method,
        path: &str,
        bearer: Option<&str>,
        body: &str,
    ) -> (u16, Value) {
        self.asked.push(format!("{method} {path}"));
        if let Some(at) = self.instead.iter().position(|(p, ..)| path.contains(p)) {
            let (_, status, said) = self.instead.remove(at);
            return (status, said);
        }
        if path == "/identity/accounts/prelogin" {
            let said = json!({"kdf": self.kdf, "kdfIterations": self.iterations});
            return (200, said);
        }
        if path == "/identity/connect/token" {
            return self.log_in(body);
        }
        if bearer != Some(&self.token) {
            return (401, Value::Null);
        }
        let ciphers = "/api/ciphers";
        match path.strip_prefix(ciphers) {
            Some(id) => self.save(id.trim_start_matches('/'), body),
            None if path.starts_with("/api/sync") => (200, self.sync.clone()),
            None if path.contains("/mini-details") => {
                let people = json!([
                    {"email": "ada@example.com", "name": "Ada", "status": 2},
                    {"email": "new@example.com", "status": 0},
                ]);
                (200, json!({"data": people}))
            }
            None => (404, Value::Null),
        }
    }

    fn log_in(&self, body: &str) -> (u16, Value) {
        let form: Vec<_> = url::form_urlencoded::parse(body.as_bytes()).collect();
        let sent = |name: &str| {
            let found = form.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| value.to_string())
        };
        let right = match sent("grant_type").as_deref() {
            Some("client_credentials") => sent("client_secret").as_deref() == Some("client-secret"),
            _ => sent("password") == Some(self.login_hash.clone()),
        };
        if !right || sent("deviceIdentifier").is_none() {
            let said = "Username or password is incorrect. Try again. You sent secrets.";
            let said = json!({"error": "invalid_grant", "errorModel": {"message": said}});
            return (400, said);
        }
        let said =
            json!({"access_token": self.token, "expires_in": 3600, "Key": self.protected_key});
        (200, said)
    }

    /// Changes the password of the item at `at`, as another machine would.
    pub fn resave(&mut self, at: usize, password: &str) {
        let cipher = &mut self.sync["ciphers"][at];
        let sealed = crypto::seal(password.as_bytes(), &Zeroizing::new(USER_KEY));
        cipher["login"]["password"] = json!(sealed.expect("sealed"));
        cipher["revisionDate"] = json!("2026-12-24T00:00:09Z");
    }

    fn save(&mut self, id: &str, body: &str) -> (u16, Value) {
        if let Some(elsewhere) = self.before_save.take() {
            elsewhere(self);
        }
        if let Some(id) = id.strip_suffix("/delete") {
            let ciphers = self.sync["ciphers"].as_array_mut().expect("a list");
            let Some(cipher) = ciphers.iter_mut().find(|c| c["id"] == id) else {
                return (404, Value::Null);
            };
            cipher["deletedDate"] = json!("2026-12-24T00:00:02Z");
            return (200, Value::Null);
        }
        let Ok(mut cipher) = serde_json::from_str::<Value>(body) else {
            return (400, Value::Null);
        };
        let key = self.user_key.as_ref();
        let reads = |v: &Value| {
            let sealed = v.as_str().unwrap_or_default();
            key.is_none_or(|key| crypto::open(sealed, key).is_ok())
        };
        // A real server can't check this; here it stops a test from passing on an item sealed
        // with the wrong key.
        if cipher["key"].is_null() && !reads(&cipher["name"]) {
            return (400, Value::Null);
        }
        let ciphers = self.sync["ciphers"].as_array_mut().expect("a list");
        let at = ciphers.iter().position(|c| c["id"] == id);
        let new_id = format!("new-{}", ciphers.len());
        cipher["id"] = json!(if at.is_some() { id } else { &new_id });
        match at {
            Some(at) => {
                if ciphers[at]["revisionDate"] != cipher["lastKnownRevisionDate"] {
                    return (400, json!({"message": "out of date"}));
                }
                cipher["revisionDate"] = json!("2026-12-24T00:00:01Z");
                ciphers[at] = cipher.clone();
            }
            None if id.is_empty() => ciphers.push(cipher.clone()),
            None => return (404, Value::Null),
        }
        (200, cipher)
    }

    /// Ends every session: only a new login is served from here on.
    pub fn end_sessions(&mut self) {
        self.token = token(self.asked.len());
    }
}
