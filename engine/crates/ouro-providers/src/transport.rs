//! The HTTP seam: a blocking, streaming-capable transport trait, the real `ureq` implementation
//! and a fixture-replaying fake.

use serde_json::Value;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("i/o error: {0}")]
    Io(String),
}

const SECRET_HEADERS: [&str; 5] = [
    "authorization",
    "x-api-key",
    "api-key",
    "proxy-authorization",
    "cookie",
];

#[derive(Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn post_json(url: &str, headers: Vec<(String, String)>, body: &Value) -> Self {
        let mut headers = headers;
        headers.push(("content-type".into(), "application/json".into()));
        Self {
            method: "POST".into(),
            url: url.into(),
            headers,
            body: body.to_string().into_bytes(),
        }
    }

    pub fn get(url: &str, headers: Vec<(String, String)>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers,
            body: Vec::new(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    pub fn body_json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let secret = SECRET_HEADERS.contains(&k.to_ascii_lowercase().as_str());
                (k.as_str(), if secret { "[redacted]" } else { v.as_str() })
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

pub fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// Reads at most `limit` bytes (lossy UTF-8); used for error bodies only.
    pub fn read_body_capped(self, limit: u64) -> String {
        let mut buf = Vec::new();
        let _ = self.body.take(limit).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

pub trait HttpTransport: Send + Sync {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportConfig {
    pub connect_timeout_ms: u64,
    /// Maximum silence between reads; a healthy stream keeps resetting it.
    pub read_timeout_ms: u64,
    pub write_timeout_ms: u64,
    pub user_agent: String,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 10_000,
            // Chosen by the agent on #3801, 2026-12-27: how long OpenAI's Codex lets a stream be
            // silent (`DEFAULT_STREAM_IDLE_TIMEOUT_MS`). Fairly sure; 120 s, before, cut thinking off.
            read_timeout_ms: 300_000,
            write_timeout_ms: 30_000,
            user_agent: "ouroboros-v2".into(),
        }
    }
}

/// Real blocking HTTP+TLS (rustls) transport. The body is handed back unread so SSE streams.
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    pub fn new(config: &TransportConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(config.connect_timeout_ms))
            .timeout_read(Duration::from_millis(config.read_timeout_ms))
            .timeout_write(Duration::from_millis(config.write_timeout_ms))
            .user_agent(&config.user_agent)
            .redirects(0)
            // ureq drops the timeouts from a connection it keeps, so a request that reused one
            // could wait for its answer for ever.
            .max_idle_connections(0)
            .build();
        Self { agent }
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new(&TransportConfig::default())
    }
}

fn from_ureq_response(resp: ureq::Response) -> HttpResponse {
    let status = resp.status();
    let mut headers = Vec::new();
    for name in resp.headers_names() {
        for value in resp.all(&name) {
            headers.push((name.clone(), value.to_string()));
        }
    }
    HttpResponse {
        status,
        headers,
        body: Box::new(resp.into_reader()),
    }
}

fn map_ureq_transport(t: &ureq::Transport) -> TransportError {
    use std::error::Error;
    let source = t
        .source()
        .and_then(|s| s.downcast_ref::<io::Error>())
        .map(io::Error::kind);
    transport_error(t.kind(), source, t.to_string())
}

fn transport_error(
    kind: ureq::ErrorKind,
    source: Option<io::ErrorKind>,
    detail: String,
) -> TransportError {
    // ureq can attach the same timeout to a failed connection and to a slow response.
    match (kind, source) {
        (
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::InvalidUrl,
            _,
        ) => TransportError::Connect(detail),
        (_, Some(io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)) => {
            TransportError::Timeout(detail)
        }
        _ => TransportError::Io(detail),
    }
}

impl HttpTransport for UreqTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut r = self.agent.request(&req.method, &req.url);
        for (k, v) in &req.headers {
            r = r.set(k, v);
        }
        let result = if req.method.eq_ignore_ascii_case("GET") {
            r.call()
        } else {
            r.send_bytes(&req.body)
        };
        match result {
            Ok(resp) | Err(ureq::Error::Status(_, resp)) => Ok(from_ureq_response(resp)),
            Err(ureq::Error::Transport(t)) => Err(map_ureq_transport(&t)),
        }
    }
}

/// A recorded response; `chunks` are delivered one per `read`, so tests control chunk boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub chunks: Vec<Vec<u8>>,
}

impl FakeResponse {
    pub fn new(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            chunks: vec![body.as_bytes().to_vec()],
        }
    }

    pub fn sse(body: &str) -> Self {
        Self::new(200, body).with_header("content-type", "text/event-stream")
    }

    pub fn json(status: u16, body: &Value) -> Self {
        Self::new(status, &body.to_string()).with_header("content-type", "application/json")
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Re-splits the body into `size`-byte chunks (can cut mid-line or mid-UTF-8).
    pub fn chunked(mut self, size: usize) -> Self {
        let all: Vec<u8> = self.chunks.concat();
        self.chunks = all
            .chunks(size.max(1))
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        self
    }
}

struct ChunkReader {
    chunks: VecDeque<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            match self.chunks.pop_front() {
                Some(next) => self.current = io::Cursor::new(next),
                None => return Ok(0),
            }
        }
    }
}

type Queued = Result<FakeResponse, TransportError>;

/// Test double: URL-substring routes (sticky) are checked first, then a FIFO queue.
/// Every request is captured for assertions.
#[derive(Default)]
pub struct FakeTransport {
    queue: Mutex<VecDeque<Queued>>,
    routes: Mutex<Vec<(String, FakeResponse)>>,
    captured: Mutex<Vec<HttpRequest>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl FakeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, response: FakeResponse) -> &Self {
        lock(&self.queue).push_back(Ok(response));
        self
    }

    pub fn push_error(&self, error: TransportError) -> &Self {
        lock(&self.queue).push_back(Err(error));
        self
    }

    pub fn route(&self, url_contains: &str, response: FakeResponse) -> &Self {
        lock(&self.routes).push((url_contains.into(), response));
        self
    }

    pub fn requests(&self) -> Vec<HttpRequest> {
        lock(&self.captured).clone()
    }

    pub fn request_count(&self) -> usize {
        lock(&self.captured).len()
    }

    pub fn last_request(&self) -> Option<HttpRequest> {
        lock(&self.captured).last().cloned()
    }
}

impl HttpTransport for FakeTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let routed = lock(&self.routes)
            .iter()
            .find(|(needle, _)| req.url.contains(needle.as_str()))
            .map(|(_, r)| r.clone());
        lock(&self.captured).push(req);
        let response = match routed {
            Some(r) => r,
            None => lock(&self.queue).pop_front().unwrap_or_else(|| {
                Err(TransportError::Connect("no fake response queued".into()))
            })?,
        };
        Ok(HttpResponse {
            status: response.status,
            headers: response.headers,
            body: Box::new(ChunkReader {
                chunks: response.chunks.into(),
                current: io::Cursor::new(Vec::new()),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_timeouts_are_not_response_timeouts() {
        for timeout in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
            let failure = |kind| transport_error(kind, Some(timeout), "timeout".into());
            for kind in [ureq::ErrorKind::Dns, ureq::ErrorKind::ConnectionFailed] {
                assert!(matches!(failure(kind), TransportError::Connect(_)));
            }
            assert!(matches!(
                failure(ureq::ErrorKind::Io),
                TransportError::Timeout(_)
            ));
        }
    }

    #[test]
    fn debug_redacts_secret_headers() {
        let req = HttpRequest::post_json(
            "https://x.test/v1",
            vec![
                ("x-api-key".into(), "test-key".into()),
                ("Authorization".into(), "Bearer test-key".into()),
                ("anthropic-version".into(), "2023-06-01".into()),
            ],
            &serde_json::json!({}),
        );
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("test-key"));
        assert!(dbg.contains("2023-06-01"));
    }

    #[test]
    fn fake_queue_routes_and_capture() {
        let t = FakeTransport::new();
        t.route("/models", FakeResponse::new(200, "routed"));
        t.push(FakeResponse::new(201, "queued"));
        let a = t
            .send(HttpRequest::get("https://h.test/models", vec![]))
            .unwrap();
        assert_eq!(a.read_body_capped(100), "routed");
        let b = t
            .send(HttpRequest::get("https://h.test/other", vec![]))
            .unwrap();
        assert_eq!(b.status, 201);
        assert!(
            t.send(HttpRequest::get("https://h.test/other", vec![]))
                .is_err()
        );
        assert_eq!(t.request_count(), 3);
    }

    #[test]
    fn chunked_reader_delivers_one_chunk_per_read() {
        let t = FakeTransport::new();
        t.push(FakeResponse::new(200, "abcdef").chunked(2));
        let mut r = t.send(HttpRequest::get("u", vec![])).unwrap().body;
        let mut buf = [0u8; 16];
        assert_eq!(r.read(&mut buf).unwrap(), 2);
        assert_eq!(r.read(&mut buf).unwrap(), 2);
    }
}
