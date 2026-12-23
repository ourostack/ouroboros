//! Streamable HTTP transport (MCP 2025-11-25): POST per message, JSON or SSE replies,
//! `Mcp-Session-Id` / `MCP-Protocol-Version` headers, optional GET listener, DELETE on close.

use super::ClientOptions;
use super::sse::read_events;
use super::transport::Transport;
use crate::error::{McpError, Result};
use crate::oauth::BearerSource;
use crate::util::lock;
use serde_json::Value;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ACCEPT_POST: &str = "application/json, text/event-stream";
const MAX_JSON_BODY: u64 = 16 * 1024 * 1024;
const MAX_LISTENER_FAILURES: u32 = 5;

struct Shared {
    url: String,
    headers: Vec<(String, String)>,
    agent: ureq::Agent,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    auth: Option<Arc<dyn BearerSource>>,
    tx: Sender<Value>,
    closed: AtomicBool,
    last_event_id: Mutex<Option<String>>,
}

pub struct HttpTransport {
    shared: Arc<Shared>,
    rx: Mutex<Option<Receiver<Value>>>,
    listen: bool,
    listener_started: AtomicBool,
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
                last_event_id: Mutex::new(None),
            }),
            rx: Mutex::new(Some(rx)),
            listen: options.listen,
            listener_started: AtomicBool::new(false),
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

    /// Passes a stream's messages on until it ends. Answers the retry delay it asked for, and
    /// whether it gave an event id.
    fn pump_sse(&self, reader: Box<dyn Read + Send + Sync>) -> (Option<u64>, bool) {
        let (mut retry, mut has_id) = (None, false);
        read_events(BufReader::new(reader), |ev| {
            if let Some(id) = &ev.id {
                has_id = true;
                *lock(&self.last_event_id) = Some(id.clone());
            }
            if ev.retry.is_some() {
                retry = ev.retry;
            }
            if !ev.data.is_empty()
                && let Ok(v) = serde_json::from_str::<Value>(&ev.data)
            {
                self.push(v);
            }
            !self.closed.load(Ordering::SeqCst)
        });
        (retry, has_id)
    }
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

impl Transport for HttpTransport {
    fn send(&self, message: &Value) -> Result<()> {
        let shared = &self.shared;
        if shared.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed);
        }
        let body = serde_json::to_string(message)
            .map_err(|e| McpError::Protocol(format!("cannot encode message: {e}")))?;
        let is_initialize = message.get("method").and_then(Value::as_str) == Some("initialize");
        let mut token = shared.token()?;
        let mut refreshed = false;
        let resp = loop {
            let mut req = shared
                .request("POST", ACCEPT_POST, token.as_deref())
                .set("Content-Type", "application/json");
            if let Some(end) = *lock(&self.startup_deadline) {
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(McpError::Timeout {
                        method: "startup".into(),
                    });
                }
                req = req.timeout(remaining);
            } else if message.get("method").and_then(Value::as_str) != Some("tools/call") {
                req = req.timeout(self.message_timeout);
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
                    lock(&shared.session_id).take();
                    return Err(McpError::SessionExpired);
                }
                Err(ureq::Error::Status(code, resp)) => return Err(status_error(code, resp)),
                Err(e) => return Err(McpError::Transport(e.to_string())),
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
            // The answer arrives through `pump_sse`. If it hasn't by the time the stream ends, it
            // won't, unless the stream gave an id to ask for the rest with.
            let resumable = shared.pump_sse(resp.into_reader()).1;
            return if resumable || message.get("id").is_none() {
                Ok(())
            } else {
                Err(McpError::Transport(
                    "the server ended its reply without an answer".into(),
                ))
            };
        }
        let mut text = String::new();
        resp.into_reader()
            .take(MAX_JSON_BODY)
            .read_to_string(&mut text)
            .map_err(|e| McpError::Transport(format!("cannot read response: {e}")))?;
        if text.trim().is_empty() {
            return Ok(());
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| McpError::Protocol(format!("response is not JSON: {e}")))?;
        shared.push(value);
        Ok(())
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
    }

    fn start_listener(&self) {
        if !self.listen
            || lock(&self.startup_deadline).is_some()
            || self.listener_started.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || run_listener(&shared));
    }

    fn close(&self) {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let session = lock(&self.shared.session_id).take();
        if session.is_some() {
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

fn run_listener(shared: &Shared) {
    let mut failures = 0u32;
    let mut retry_ms = 500u64;
    while !shared.closed.load(Ordering::SeqCst) {
        let token = shared.token().ok().flatten();
        let mut req = shared.request("GET", "text/event-stream", token.as_deref());
        if let Some(id) = lock(&shared.last_event_id).as_deref() {
            req = req.set("Last-Event-ID", id);
        }
        match req.call() {
            Ok(resp) if is_sse(&resp) && resp.status() == 200 => {
                failures = 0;
                if let (Some(r), _) = shared.pump_sse(resp.into_reader()) {
                    retry_ms = r;
                }
            }
            // 405 and friends: the server offers no server-initiated stream.
            Ok(_) | Err(ureq::Error::Status(_, _)) => return,
            Err(_) => {
                failures += 1;
                if failures >= MAX_LISTENER_FAILURES {
                    return;
                }
            }
        }
        sleep_unless_closed(shared, Duration::from_millis(retry_ms.clamp(10, 30_000)));
    }
}
