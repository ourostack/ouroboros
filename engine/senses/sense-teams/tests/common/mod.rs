#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Shared test fixtures: a throwaway RSA key, a token signer and a fake Bot Framework service.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::traits::PublicKeyParts;
use rsa::{Pkcs1v15Sign, RsaPrivateKey};
use sense_teams::jwt::Jwk;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Response, Server};

pub const APP_ID: &str = "00000000-0000-0000-0000-00000000a001";

pub struct TestKey {
    pub private: RsaPrivateKey,
    pub jwk: Jwk,
}

impl TestKey {
    pub fn jwk_json(&self) -> Value {
        json!({"kty": self.jwk.kty, "kid": self.jwk.kid, "n": self.jwk.n, "e": self.jwk.e})
    }
}

fn make_key(kid: &str) -> TestKey {
    let private = RsaPrivateKey::new(&mut rand_core::OsRng, 1024).unwrap();
    let jwk = Jwk {
        kty: "RSA".into(),
        kid: kid.into(),
        n: URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()),
        e: URL_SAFE_NO_PAD.encode(private.e().to_bytes_be()),
    };
    TestKey { private, jwk }
}

pub fn key() -> &'static TestKey {
    static K: OnceLock<TestKey> = OnceLock::new();
    K.get_or_init(|| make_key("k1"))
}

/// A second key, with the same key id, that the validator does not trust.
pub fn rogue_key() -> &'static TestKey {
    static K: OnceLock<TestKey> = OnceLock::new();
    K.get_or_init(|| make_key("k1"))
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn claims(service_url: &str) -> Value {
    json!({
        "iss": "https://api.botframework.com",
        "aud": APP_ID,
        "exp": now_secs() + 3600,
        "nbf": now_secs() - 60,
        "serviceurl": service_url,
    })
}

pub fn sign_with(k: &TestKey, kid: &str, claims: &Value) -> String {
    let header =
        URL_SAFE_NO_PAD.encode(json!({"alg": "RS256", "typ": "JWT", "kid": kid}).to_string());
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signed = format!("{header}.{payload}");
    let sig = k
        .private
        .sign(
            Pkcs1v15Sign::new::<Sha256>(),
            &Sha256::digest(signed.as_bytes()),
        )
        .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig))
}

pub fn bearer(service_url: &str) -> String {
    format!("Bearer {}", sign_with(key(), "k1", &claims(service_url)))
}

#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
    pub body: Value,
}

struct Scripted {
    status: u16,
    retry_after: Option<u64>,
    body: Option<String>,
}

type ServedFiles = Arc<Mutex<HashMap<String, (Vec<u8>, Option<String>)>>>;

/// Fake Bot Framework connector plus static file host, on a loopback port.
pub struct Fake {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Req>>>,
    script: Arc<Mutex<VecDeque<Scripted>>>,
    get_script: Arc<Mutex<VecDeque<u16>>>,
    files: ServedFiles,
    stop: Arc<AtomicBool>,
}

impl Fake {
    pub fn start() -> Fake {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script: Arc<Mutex<VecDeque<Scripted>>> = Arc::new(Mutex::new(VecDeque::new()));
        let get_script: Arc<Mutex<VecDeque<u16>>> = Arc::new(Mutex::new(VecDeque::new()));
        let files = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (r, s, gs, f, st) = (
            Arc::clone(&requests),
            Arc::clone(&script),
            Arc::clone(&get_script),
            Arc::clone(&files),
            Arc::clone(&stop),
        );
        let ids = AtomicU64::new(1);
        std::thread::spawn(move || {
            while !st.load(Ordering::SeqCst) {
                let Ok(Some(mut req)) = server.recv_timeout(std::time::Duration::from_millis(50))
                else {
                    continue;
                };
                let method = req.method().to_string();
                let path = req.url().to_string();
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.as_str().to_string());
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                if method == "GET" {
                    r.lock().unwrap().push(Req {
                        method,
                        path: path.clone(),
                        auth,
                        body: Value::Null,
                    });
                    if let Some(status) = gs.lock().unwrap().pop_front()
                        && status >= 400
                    {
                        let _ = req.respond(Response::from_string("{}").with_status_code(status));
                        continue;
                    }
                    let found = f.lock().unwrap().get(&path).cloned();
                    let _ = match found {
                        Some((bytes, ct)) => {
                            let mut resp = Response::from_data(bytes);
                            if let Some(ct) = ct
                                && let Ok(h) = Header::from_bytes("Content-Type", ct)
                            {
                                resp = resp.with_header(h);
                            }
                            req.respond(resp)
                        }
                        None => req.respond(Response::from_string("").with_status_code(404)),
                    };
                    continue;
                }
                r.lock().unwrap().push(Req {
                    method,
                    path,
                    auth,
                    body: serde_json::from_str(&body).unwrap_or(Value::Null),
                });
                let scripted = s.lock().unwrap().pop_front();
                let response = match scripted {
                    Some(sc) if sc.status >= 400 => {
                        let mut resp =
                            Response::from_string(sc.body.unwrap_or_else(|| "{}".to_string()))
                                .with_status_code(sc.status);
                        if let Some(ra) = sc.retry_after {
                            resp = resp.with_header(
                                Header::from_bytes("Retry-After", ra.to_string()).unwrap(),
                            );
                        }
                        resp
                    }
                    _ => Response::from_string(
                        json!({"id": format!("m{}", ids.fetch_add(1, Ordering::SeqCst))})
                            .to_string(),
                    ),
                };
                let _ = req.respond(response);
            }
        });
        Fake {
            url,
            requests,
            script,
            get_script,
            files,
            stop,
        }
    }

    /// The next POST/PUT answers with this status instead of success.
    pub fn fail_next(&self, status: u16, retry_after: Option<u64>) {
        self.script.lock().unwrap().push_back(Scripted {
            status,
            retry_after,
            body: None,
        });
    }

    /// The next POST/PUT answers with this status and custom JSON body.
    pub fn fail_next_with_body(&self, status: u16, retry_after: Option<u64>, body: &str) {
        self.script.lock().unwrap().push_back(Scripted {
            status,
            retry_after,
            body: Some(body.into()),
        });
    }

    /// The next GET answers with this status instead of serving the file.
    pub fn fail_next_get(&self, status: u16) {
        self.get_script.lock().unwrap().push_back(status);
    }

    pub fn serve_file(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), (bytes.to_vec(), None));
    }

    pub fn serve_file_with_ct(&self, path: &str, bytes: &[u8], content_type: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), (bytes.to_vec(), Some(content_type.into())));
    }

    pub fn posts(&self) -> Vec<Req> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method != "GET")
            .cloned()
            .collect()
    }

    pub fn wait_posts(&self, n: usize) -> Vec<Req> {
        for _ in 0..200 {
            let p = self.posts();
            if p.len() >= n {
                return p;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        self.posts()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// A user message activity as Teams sends it.
pub fn message(service_url: &str, id: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "timestamp": "2030-01-02T03:04:05.678Z",
        "serviceUrl": service_url,
        "channelId": "msteams",
        "from": {"id": "29:user-1", "name": "Sam Example", "aadObjectId": "aad-user-1"},
        "recipient": {"id": "28:bot-1", "name": "Bot"},
        "conversation": {"id": "19:conv-1@thread.v2", "conversationType": "personal", "tenantId": "tenant-1"},
        "text": text,
        "channelData": {"tenant": {"id": "tenant-1"}},
    })
}
