//! Streamable HTTP transport (MCP 2025-11-25): POST per message, JSON or SSE replies,
//! `Mcp-Session-Id` / `MCP-Protocol-Version` headers, optional GET listener, DELETE on close.

use super::ClientOptions;
use super::sse::read_events;
use super::transport::Transport;
use crate::error::{McpError, Result};
use crate::oauth::BearerSource;
use crate::util::lock;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{BufReader, ErrorKind, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ACCEPT_POST: &str = "application/json, text/event-stream";
const MAX_JSON_BODY: u64 = 16 * 1024 * 1024;
const LISTENER_RETRY_MS: u64 = 500;

struct Shared {
    url: String,
    headers: Vec<(String, String)>,
    agent: ureq::Agent,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    auth: Option<Arc<dyn BearerSource>>,
    tx: Sender<Value>,
    closed: AtomicBool,
    session_ended: AtomicBool,
    /// Whether a thread reads the GET stream, or tries to.
    listening: AtomicBool,
    /// How often the GET stream opened, or turned out not to be offered: what changed before that
    /// went unheard.
    opened: AtomicU64,
    /// The GET stream isn't open, and the server hasn't said that it offers none.
    deaf: AtomicBool,
    /// The last event id of the GET stream.
    last_event_id: Mutex<Option<String>>,
    /// The ids of the messages being sent and the replies being read; a cancelled one is taken out.
    reading: Mutex<HashSet<String>>,
}

/// What a stream that ended had said.
#[derive(Default)]
struct Ended {
    /// It carried the answer to the request it was the reply to.
    answered: bool,
    last_id: Option<String>,
    retry_ms: Option<u64>,
    /// Why it could not be read on, when it did not just end.
    failed: Option<ErrorKind>,
}

pub struct HttpTransport {
    shared: Arc<Shared>,
    rx: Mutex<Option<Receiver<Value>>>,
    listen: bool,
    startup_deadline: Mutex<Option<Instant>>,
    message_timeout: Duration,
}

pub struct HttpTransportOptions {
    pub headers: Vec<(String, String)>,
    pub auth: Option<Arc<dyn BearerSource>>,
    /// Open the optional GET stream for server-initiated messages after the handshake.
    pub listen: bool,
    pub read_timeout: Duration,
    /// How long any message but a tool call may take, its reply included.
    pub message_timeout: Duration,
}

impl Default for HttpTransportOptions {
    fn default() -> Self {
        Self {
            headers: Vec::new(),
            auth: None,
            listen: true,
            read_timeout: Duration::from_secs(300),
            message_timeout: ClientOptions::default().request_timeout,
        }
    }
}

impl HttpTransport {
    pub fn new(url: &str, options: HttpTransportOptions) -> Self {
        let (tx, rx) = channel();
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(options.read_timeout)
            .redirects(0)
            .build();
        Self {
            shared: Arc::new(Shared {
                url: url.to_string(),
                headers: options.headers,
                agent,
                session_id: Mutex::new(None),
                protocol_version: Mutex::new(None),
                auth: options.auth,
                tx,
                closed: AtomicBool::new(false),
                session_ended: AtomicBool::new(false),
                listening: AtomicBool::new(false),
                opened: AtomicU64::new(0),
                deaf: AtomicBool::new(false),
                last_event_id: Mutex::new(None),
                reading: Mutex::default(),
            }),
            rx: Mutex::new(Some(rx)),
            listen: options.listen,
            startup_deadline: Mutex::new(None),
            message_timeout: options.message_timeout,
        }
    }

    pub fn session_id(&self) -> Option<String> {
        lock(&self.shared.session_id).clone()
    }

    /// Includes every discovery page and session retry in the same startup budget.
    pub fn start_before(self, deadline: Instant) -> Self {
        *lock(&self.startup_deadline) = Some(deadline);
        self
    }

    pub fn finish_startup(&self) {
        lock(&self.startup_deadline).take();
        self.start_listener();
    }
}

impl Shared {
    fn request(&self, method: &str, accept: &str, token: Option<&str>) -> ureq::Request {
        let mut req = self.agent.request(method, &self.url).set("Accept", accept);
        for (k, v) in &self.headers {
            req = req.set(k, v);
        }
        if let Some(id) = lock(&self.session_id).as_deref() {
            req = req.set("Mcp-Session-Id", id);
        }
        if let Some(v) = lock(&self.protocol_version).as_deref() {
            req = req.set("MCP-Protocol-Version", v);
        }
        if let Some(t) = token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        req
    }

    /// Records that the server forgot `session`, unless another one has replaced it.
    fn end_session(&self, session: Option<&str>) {
        if lock(&self.session_id).as_deref() == session {
            self.session_ended.store(true, Ordering::SeqCst);
        }
    }

    fn token(&self) -> Result<Option<String>> {
        match &self.auth {
            Some(a) => a.token(),
            None => Ok(None),
        }
    }

    fn push(&self, value: Value) {
        match value {
            Value::Array(items) => items.into_iter().for_each(|v| {
                let _ = self.tx.send(v);
            }),
            v => {
                let _ = self.tx.send(v);
            }
        }
    }

    /// Passes a stream's messages on until it ends. `request` is the id of the one it answers.
    fn pump_sse(&self, resp: ureq::Response, request: Option<&Value>) -> Ended {
        let mut ended = Ended::default();
        let read = read_events(BufReader::new(resp.into_reader()), |ev| {
            ended.last_id = ev.id.or(ended.last_id.take());
            ended.retry_ms = ev.retry.or(ended.retry_ms);
            if !ev.data.is_empty()
                && let Ok(v) = serde_json::from_str::<Value>(&ev.data)
            {
                let answers = |v: &Value| v["method"].is_null() && v.get("id") == request;
                ended.answered |= request.is_some()
                    && (answers(&v) || v.as_array().is_some_and(|all| all.iter().any(answers)));
                self.push(v);
            }
            !self.closed.load(Ordering::SeqCst)
        });
        ended.failed = read.err().map(|e| e.kind());
        ended
    }

    /// Reads the stream that replies to `request` until its answer has come. A server may end the
    /// stream before that, and be asked for the rest with the last event id it gave. Nothing else
    /// asks: the GET stream is another one, and may be open, or not offered at all.
    fn read_reply(
        &self,
        mut resp: ureq::Response,
        request: &Value,
        left: &dyn Fn() -> Result<Option<Duration>>,
    ) -> Result<()> {
        let (mut last_id, mut retry_ms) = (None, LISTENER_RETRY_MS);
        loop {
            let ended = self.pump_sse(resp, Some(request));
            if ended.answered || !lock(&self.reading).contains(&request.to_string()) {
                return Ok(());
            }
            if self.closed.load(Ordering::SeqCst) {
                return Err(McpError::Closed);
            }
            match ended.failed {
                Some(ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    return Err(McpError::Timeout {
                        method: "reply".into(),
                    });
                }
                // Asked for the rest, the server would send the same again.
                Some(ErrorKind::InvalidData) => {
                    return Err(McpError::Protocol("the reply is too large to read".into()));
                }
                _ => {}
            }
            let lost =
                || McpError::Transport("the server ended its reply without an answer".into());
            last_id = ended.last_id.or(last_id);
            retry_ms = ended.retry_ms.unwrap_or(retry_ms);
            let from = last_id.as_deref().ok_or_else(lost)?;
            sleep_unless_closed(self, Duration::from_millis(retry_ms.clamp(10, 30_000)));
            if !lock(&self.reading).contains(&request.to_string()) {
                return Ok(());
            }
            let mut req = self
                .request("GET", "text/event-stream", self.token()?.as_deref())
                .set("Last-Event-ID", from);
            if let Some(left) = left()? {
                req = req.timeout(left);
            }
            resp = req.call().map_err(|_| lost())?;
            if !is_sse(&resp) {
                return Err(lost());
            }
        }
    }
}

/// Whether reading stopped because nothing came for too long, not because the server is gone.
fn timed_out(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

fn reply_error(e: &ureq::Transport) -> McpError {
    let io = std::error::Error::source(e).and_then(|e| e.downcast_ref::<std::io::Error>());
    if e.kind() == ureq::ErrorKind::Io && io.is_some_and(timed_out) {
        return McpError::Timeout {
            method: "reply".into(),
        };
    }
    McpError::Transport(e.to_string())
}

fn status_error(code: u16, resp: ureq::Response) -> McpError {
    let mut body = String::new();
    let _ = resp.into_reader().take(2048).read_to_string(&mut body);
    McpError::Http { status: code, body }
}

fn is_sse(resp: &ureq::Response) -> bool {
    resp.content_type()
        .eq_ignore_ascii_case("text/event-stream")
}

impl HttpTransport {
    fn post(&self, message: &Value) -> Result<()> {
        let shared = &self.shared;
        if shared.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed);
        }
        let body = serde_json::to_string(message)
            .map_err(|e| McpError::Protocol(format!("cannot encode message: {e}")))?;
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("notifications/cancelled") {
            lock(&shared.reading).remove(&message["params"]["requestId"].to_string());
        }
        let is_initialize = method == Some("initialize");
        // Only a tool call may last as long as it gets on, once the server has started.
        let end = lock(&self.startup_deadline).or_else(|| {
            (method != Some("tools/call")).then(|| Instant::now() + self.message_timeout)
        });
        let left = || match end.map(|end| end.saturating_duration_since(Instant::now())) {
            Some(left) if left.is_zero() => Err(McpError::Timeout {
                method: "startup".into(),
            }),
            left => Ok(left),
        };
        let mut token = shared.token()?;
        let mut refreshed = false;
        let session = lock(&shared.session_id).clone();
        let resp = loop {
            let mut req = shared
                .request("POST", ACCEPT_POST, token.as_deref())
                .set("Content-Type", "application/json");
            if let Some(left) = left()? {
                req = req.timeout(left);
            }
            match req.send_string(&body) {
                Ok(resp) => break resp,
                Err(ureq::Error::Status(401, resp)) => {
                    let www = resp.header("www-authenticate").map(String::from);
                    if !refreshed && let Some(auth) = &shared.auth {
                        refreshed = true;
                        if let Some(fresh) = auth.refresh()? {
                            token = Some(fresh);
                            continue;
                        }
                    }
                    return Err(McpError::Unauthorized {
                        www_authenticate: www,
                    });
                }
                Err(ureq::Error::Status(404, _))
                    if !is_initialize && lock(&shared.session_id).is_some() =>
                {
                    // The id stays, so that nothing else goes out without a session.
                    shared.end_session(session.as_deref());
                    return Err(McpError::SessionExpired);
                }
                Err(ureq::Error::Status(code, resp)) => return Err(status_error(code, resp)),
                Err(ureq::Error::Transport(e)) => return Err(reply_error(&e)),
            }
        };
        if let Some(id) = resp.header("mcp-session-id") {
            *lock(&shared.session_id) = Some(id.to_string());
        }
        let status = resp.status();
        if status >= 300 {
            return Err(McpError::Http {
                status,
                body: String::new(),
            });
        }
        if status == 202 || status == 204 {
            return Ok(());
        }
        if is_sse(&resp) {
            // Our answers to the server's questions have an id too, but nothing answers those.
            let Some(id) = message.get("id").filter(|_| method.is_some()) else {
                shared.pump_sse(resp, None);
                return Ok(());
            };
            return shared.read_reply(resp, id, &left);
        }
        let mut text = String::new();
        resp.into_reader()
            .take(MAX_JSON_BODY)
            .read_to_string(&mut text)
            .map_err(|e| match timed_out(&e) {
                true => McpError::Timeout {
                    method: "reply".into(),
                },
                false => McpError::Transport(format!("cannot read response: {e}")),
            })?;
        if text.trim().is_empty() {
            return Ok(());
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| McpError::Protocol(format!("response is not JSON: {e}")))?;
        shared.push(value);
        Ok(())
    }
}

impl Transport for HttpTransport {
    fn send(&self, message: &Value) -> Result<()> {
        // Our answer to a server's question carries the question's id, which can equal a request's.
        let asks = message.get("method").is_some();
        let id = message.get("id").filter(|_| asks).map(Value::to_string);
        // From before it goes out, so that a cancel is never too early to stop the reading.
        if let Some(id) = &id {
            lock(&self.shared.reading).insert(id.clone());
        }
        let sent = self.post(message);
        if let Some(id) = &id {
            lock(&self.shared.reading).remove(id);
        }
        sent
    }

    fn take_inbound(&self) -> Option<Receiver<Value>> {
        lock(&self.rx).take()
    }

    fn set_protocol_version(&self, version: &str) {
        *lock(&self.shared.protocol_version) = Some(version.to_string());
    }

    fn reset_session(&self) {
        lock(&self.shared.session_id).take();
        lock(&self.shared.protocol_version).take();
        lock(&self.shared.last_event_id).take();
        self.shared.session_ended.store(false, Ordering::SeqCst);
    }

    fn session_ended(&self) -> bool {
        self.shared.session_ended.load(Ordering::SeqCst)
    }

    fn unheard(&self) -> u64 {
        self.shared.opened.load(Ordering::SeqCst)
    }

    fn deaf(&self) -> bool {
        self.shared.deaf.load(Ordering::SeqCst)
    }

    fn start_listener(&self) {
        if !self.listen
            || lock(&self.startup_deadline).is_some()
            || self.shared.listening.swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.shared.deaf.store(true, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            run_listener(&shared);
            shared.listening.store(false, Ordering::SeqCst);
        });
    }

    fn close(&self) {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let session = lock(&self.shared.session_id).take();
        if session.is_some() && !self.session_ended() {
            let token = self.shared.token().ok().flatten();
            let req = self.shared.agent.delete(&self.shared.url);
            let mut req = req.timeout(Duration::from_secs(2));
            for (k, v) in &self.shared.headers {
                req = req.set(k, v);
            }
            if let Some(id) = &session {
                req = req.set("Mcp-Session-Id", id);
            }
            if let Some(v) = lock(&self.shared.protocol_version).as_deref() {
                req = req.set("MCP-Protocol-Version", v);
            }
            if let Some(t) = token {
                req = req.set("Authorization", &format!("Bearer {t}"));
            }
            let _ = req.call();
        }
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

fn sleep_unless_closed(shared: &Shared, total: Duration) {
    let step = Duration::from_millis(20);
    let mut waited = Duration::ZERO;
    while waited < total && !shared.closed.load(Ordering::SeqCst) {
        std::thread::sleep(step.min(total - waited));
        waited += step;
    }
}

/// Reads the GET stream for as long as the server offers one, through outages.
fn run_listener(shared: &Shared) {
    let mut offered = false;
    let mut failures = 0u32;
    let mut retry_ms = LISTENER_RETRY_MS;
    while !shared.closed.load(Ordering::SeqCst) {
        if shared.session_ended.load(Ordering::SeqCst) {
            // Until a new session starts, or the client closes.
            sleep_unless_closed(shared, Duration::from_millis(retry_ms.clamp(10, 1_000)));
            continue;
        }
        let token = shared.token().ok().flatten();
        let session = lock(&shared.session_id).clone();
        let mut req = shared.request("GET", "text/event-stream", token.as_deref());
        if let Some(id) = lock(&shared.last_event_id).as_deref() {
            req = req.set("Last-Event-ID", id);
        }
        match req.call() {
            Ok(resp) if is_sse(&resp) && resp.status() == 200 => {
                offered = true;
                failures = 0;
                // Counted first: whoever sees that it is open also sees that something was missed.
                shared.opened.fetch_add(1, Ordering::SeqCst);
                shared.deaf.store(false, Ordering::SeqCst);
                let ended = shared.pump_sse(resp, None);
                shared.deaf.store(true, Ordering::SeqCst);
                retry_ms = ended.retry_ms.unwrap_or(retry_ms);
                if ended.last_id.is_some() {
                    *lock(&shared.last_event_id) = ended.last_id;
                }
            }
            Err(ureq::Error::Status(404, _)) if offered && session.is_some() => {
                shared.end_session(session.as_deref());
            }
            // Once offered, a stream is missed whatever the answer: a proxy may give any in an outage.
            // Before that, a passing error leaves open whether there is one, and every other answer
            // says that there isn't. A 404 or a page may be a proxy's too, so it is asked again.
            reply => {
                let passing = match reply {
                    Err(ureq::Error::Status(code, _)) => {
                        matches!(code, 408 | 425 | 429 | 500 | 502..=599)
                    }
                    Err(ureq::Error::Transport(_)) => true,
                    Ok(_) => false,
                };
                if offered || passing {
                    shared.deaf.store(true, Ordering::SeqCst);
                } else {
                    if shared.deaf.load(Ordering::SeqCst) {
                        shared.opened.fetch_add(1, Ordering::SeqCst);
                        shared.deaf.store(false, Ordering::SeqCst);
                    }
                    if !matches!(reply, Ok(_) | Err(ureq::Error::Status(404, _))) {
                        return;
                    }
                }
                failures = failures.saturating_add(1);
            }
        }
        let wait = retry_ms.saturating_mul(1 << failures.min(6));
        sleep_unless_closed(shared, Duration::from_millis(wait.clamp(10, 30_000)));
    }
}
