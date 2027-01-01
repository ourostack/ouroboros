use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::PrivateKey;
use rsa::sha2::Sha256;
use rsa::traits::PublicKeyParts;
use sense_teams::jwt::Jwk;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Response, Server};

pub const APP_ID: &str = "00000000-0000-0000-0000-00000000a001";

pub struct TestKey {
    pub private: PrivateKey,
    pub jwk: Jwk,
}

impl TestKey {
    pub fn jwk_json(&self) -> Value {
        json!({"kty": self.jwk.kty, "kid": self.jwk.kid, "n": self.jwk.n, "e": self.jwk.e})
    }
}

fn make_key(kid: &str) -> TestKey {
    let private = PrivateKey::new(&mut rand::rngs::SysRng, 1024).unwrap();
    let jwk = Jwk {
        kty: "RSA".into(),
        kid: kid.into(),
        n: URL_SAFE_NO_PAD.encode(private.n_bytes()),
        e: URL_SAFE_NO_PAD.encode(private.e_bytes()),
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
        .pkcs1v15_sign::<Sha256>(signed.as_bytes())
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
    only_stream: bool,
}

/// Run once Teams has taken the numbered request, whose answer is then lost.
type LostAnswer = Arc<Mutex<Option<(usize, Box<dyn FnOnce() + Send>)>>>;
type ServedFiles = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// A message in the chat, as the person sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub id: String,
    pub text: String,
    /// Still being streamed.
    pub open: bool,
    pieces: u64,
}

/// Does to the chat what Teams does with one request, by the rules on its "Stream agent
/// messages" page: a piece holds the whole text so far, carries the next number and names its
/// stream, and nothing follows the final. Gives back the answer, or the refusal.
fn teams_takes(chat: &mut Vec<Shown>, new_id: String, req: &Req) -> Result<Value, String> {
    let text = req.body["text"].as_str().unwrap_or_default().to_string();
    let info = req.body["entities"]
        .as_array()
        .and_then(|e| e.iter().find(|e| e["type"] == "streaminfo"));
    if req.method == "PUT" {
        let id = req.path.rsplit('/').next().unwrap_or_default();
        let shown = chat.iter_mut().find(|m| m.id == id).ok_or("no message")?;
        shown.text = text;
        shown.open = false;
        return Ok(json!({"id": id}));
    }
    let Some(info) = info else {
        if req.body["type"] == "message" {
            chat.push(Shown {
                id: new_id.clone(),
                text,
                open: false,
                pieces: 0,
            });
        }
        return Ok(json!({"id": new_id}));
    };
    let last = info["streamType"] == "final";
    if (req.body["type"] == "message") != last {
        return Err("Bad stream activity type".into());
    }
    let Some(id) = info["streamId"].as_str() else {
        if last || info["streamSequence"] != 1 {
            return Err("A stream starts with piece 1".into());
        }
        chat.push(Shown {
            id: new_id.clone(),
            text,
            open: true,
            pieces: 1,
        });
        return Ok(json!({"id": new_id}));
    };
    let shown = chat.iter_mut().find(|m| m.id == id).ok_or("no stream")?;
    if !shown.open {
        return Err("Content stream was already completed streamed message".into());
    }
    if !text.starts_with(&shown.text) {
        return Err("Content stream is not allowed".into());
    }
    if last == info.get("streamSequence").is_some()
        || !last && info["streamSequence"] != shown.pieces + 1
    {
        return Err("Bad stream sequence".into());
    }
    shown.pieces += 1;
    shown.text = text;
    shown.open = !last;
    Ok(json!({}))
}

/// Fake Bot Framework connector plus static file host, on a loopback port.
pub struct Fake {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Req>>>,
    chat: Arc<Mutex<Vec<Shown>>>,
    script: Arc<Mutex<VecDeque<Scripted>>>,
    get_script: Arc<Mutex<VecDeque<u16>>>,
    files: ServedFiles,
    lost: LostAnswer,
    lost_stream: LostAnswer,
    stop: Arc<AtomicBool>,
}

impl Fake {
    pub fn start() -> Fake {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let chat = Arc::new(Mutex::new(Vec::new()));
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
        let lost: LostAnswer = Arc::default();
        let losing = Arc::clone(&lost);
        let lost_stream: LostAnswer = Arc::default();
        let losing_stream = Arc::clone(&lost_stream);
        let shown = Arc::clone(&chat);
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
                        Some(bytes) => req.respond(Response::from_data(bytes)),
                        None => req.respond(Response::from_string("").with_status_code(404)),
                    };
                    continue;
                }
                let request = Req {
                    method,
                    path,
                    auth,
                    body: serde_json::from_str(&body).unwrap_or(Value::Null),
                };
                r.lock().unwrap().push(request.clone());
                let is_stream = request.body["entities"].as_array().is_some_and(|entities| {
                    entities.iter().any(|entity| entity["type"] == "streaminfo")
                });
                let scripted = {
                    let mut script = s.lock().unwrap();
                    if script
                        .front()
                        .is_some_and(|item| item.only_stream && !is_stream)
                    {
                        None
                    } else {
                        script.pop_front()
                    }
                };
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
                    _ => {
                        let id = format!("m{}", ids.fetch_add(1, Ordering::SeqCst));
                        match teams_takes(&mut shown.lock().unwrap(), id, &request) {
                            Ok(answer) => Response::from_string(answer.to_string()),
                            Err(why) => Response::from_string(
                                json!({"error": {"code": "ContentStreamNotAllowed", "message": why}})
                                    .to_string(),
                            )
                            .with_status_code(403),
                        }
                    }
                };
                let losing = if is_stream && losing_stream.lock().unwrap().is_some() {
                    &losing_stream
                } else {
                    &losing
                };
                let next = losing.lock().unwrap().take();
                let response = match next {
                    Some((1, then)) => {
                        then();
                        Response::from_string("{}").with_status_code(500)
                    }
                    Some((n, then)) => {
                        *losing.lock().unwrap() = Some((n - 1, then));
                        response
                    }
                    None => response,
                };
                let _ = req.respond(response);
            }
        });
        Fake {
            url,
            requests,
            chat,
            script,
            get_script,
            files,
            lost,
            lost_stream,
            stop,
        }
    }

    /// Teams takes the `n`th POST/PUT from now, `then` runs, and the answer never says it did.
    pub fn lose_answer(&self, n: usize, then: impl FnOnce() + Send + 'static) {
        *self.lost.lock().unwrap() = Some((n, Box::new(then)));
    }

    pub fn lose_stream_answer(&self) {
        *self.lost_stream.lock().unwrap() = Some((1, Box::new(|| {})));
    }

    pub fn fail_next_stream(&self, status: u16) {
        self.script.lock().unwrap().push_back(Scripted {
            status,
            retry_after: None,
            body: None,
            only_stream: true,
        });
    }

    /// The next POST/PUT answers with this status instead of success.
    pub fn fail_next(&self, status: u16, retry_after: Option<u64>) {
        self.script.lock().unwrap().push_back(Scripted {
            status,
            retry_after,
            body: None,
            only_stream: false,
        });
    }

    /// The next POST/PUT answers with this status and custom JSON body.
    pub fn fail_next_with_body(&self, status: u16, retry_after: Option<u64>, body: &str) {
        self.script.lock().unwrap().push_back(Scripted {
            status,
            retry_after,
            body: Some(body.into()),
            only_stream: false,
        });
    }

    /// `ok` POST/PUTs succeed, then one answers with this status.
    pub fn fail_next_after(&self, ok: usize, status: u16) {
        for _ in 0..ok {
            self.fail_next(200, None);
        }
        self.fail_next(status, None);
    }

    /// The next GET answers with this status instead of serving the file.
    pub fn fail_next_get(&self, status: u16) {
        self.get_script.lock().unwrap().push_back(status);
    }

    pub fn serve_file(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), bytes.to_vec());
    }

    /// The chat as the person sees it now, oldest first.
    pub fn chat(&self) -> Vec<Shown> {
        self.chat.lock().unwrap().clone()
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
