//! Loopback-only Streamable HTTP server for [`McpServer`], hand-written on `std::net`.

use super::{Connection, McpServer};
use crate::SUPPORTED_VERSIONS;
use crate::error::{McpError, Result};
use crate::jsonrpc::{INVALID_REQUEST, PARSE_ERROR, RpcError, response_err};
use crate::util::{Url, lock};
use ouro_core::{OsRng, random_hex};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MCP_PATH: &str = "/mcp";
pub const DEFAULT_MAX_BODY: usize = 1024 * 1024;
const MAX_HEADER_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_CONNECTIONS: usize = 64;
const MAX_SESSIONS: usize = 256;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

struct State {
    server: Arc<McpServer>,
    sessions: Mutex<HashMap<String, Arc<Connection>>>,
    max_body: usize,
    bearer_token: Option<String>,
    active: AtomicUsize,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub struct HttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    /// Binds a loopback address (e.g. `127.0.0.1:0`); anything else is refused.
    pub fn bind(addr: &str, server: Arc<McpServer>) -> Result<Self> {
        Self::bind_with_auth(addr, server, None, DEFAULT_MAX_BODY)
    }

    pub fn bind_with_limit(addr: &str, server: Arc<McpServer>, max_body: usize) -> Result<Self> {
        Self::bind_with_auth(addr, server, None, max_body)
    }

    /// Binds a loopback address with optional bearer-token authentication enforced on every route.
    pub fn bind_with_auth(
        addr: &str,
        server: Arc<McpServer>,
        bearer_token: Option<String>,
        max_body: usize,
    ) -> Result<Self> {
        let resolved: Vec<SocketAddr> = addr
            .to_socket_addrs()
            .map_err(|e| McpError::Config(format!("cannot resolve `{addr}`: {e}")))?
            .collect();
        if resolved.is_empty() || resolved.iter().any(|a| !a.ip().is_loopback()) {
            return Err(McpError::Config(format!(
                "refusing to bind non-loopback address `{addr}`"
            )));
        }
        let listener = TcpListener::bind(resolved.as_slice())?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(State {
            server,
            sessions: Mutex::new(HashMap::new()),
            max_body,
            bearer_token,
            active: AtomicUsize::new(0),
        });
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                if state.active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    state.active.fetch_sub(1, Ordering::SeqCst);
                    let mut s = stream;
                    let _ = write_response(&mut s, &Resp::status(503, "Service Unavailable"));
                    continue;
                }
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    struct ActiveGuard(Arc<State>);
                    impl Drop for ActiveGuard {
                        fn drop(&mut self) {
                            self.0.active.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let _guard = ActiveGuard(Arc::clone(&state));
                    serve_connection(&state, stream);
                });
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The endpoint clients should use.
    pub fn url(&self) -> String {
        format!("http://{}{MCP_PATH}", self.addr)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A throwaway connection wakes the blocking accept.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Resp {
    code: u16,
    reason: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn status(code: u16, reason: &'static str) -> Self {
        Self {
            code,
            reason,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn json(code: u16, reason: &'static str, value: &Value) -> Self {
        let mut r = Self::status(code, reason);
        r.headers.push(("Content-Type", "application/json".into()));
        r.body = serde_json::to_vec(value).unwrap_or_default();
        r
    }

    fn sse(value: &Value) -> Self {
        let mut r = Self::status(200, "OK");
        r.headers.push(("Content-Type", "text/event-stream".into()));
        r.headers.push(("Cache-Control", "no-cache".into()));
        r.body = format!("event: message\ndata: {value}\n\n").into_bytes();
        r
    }

    fn error(code: u16, reason: &'static str, rpc: i64, message: &str) -> Self {
        Self::json(
            code,
            reason,
            &response_err(Value::Null, &RpcError::new(rpc, message)),
        )
    }
}

fn write_response(stream: &mut TcpStream, resp: &Resp) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.code, resp.reason);
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        resp.body.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

enum ReadError {
    Reply(Resp),
    Gone,
}

fn bad(code: u16, reason: &'static str) -> ReadError {
    ReadError::Reply(Resp::status(code, reason))
}

fn read_line(reader: &mut BufReader<TcpStream>) -> std::result::Result<String, ReadError> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take(MAX_HEADER_LINE as u64 + 1)
        .read_line(&mut line)
        .map_err(|_| ReadError::Gone)?;
    if n == 0 {
        return Err(ReadError::Gone);
    }
    if line.len() > MAX_HEADER_LINE {
        return Err(bad(431, "Request Header Fields Too Large"));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn read_request(
    reader: &mut BufReader<TcpStream>,
    max_body: usize,
) -> std::result::Result<Req, ReadError> {
    let request_line = read_line(reader)?;
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(bad(400, "Bad Request"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(bad(505, "HTTP Version Not Supported"));
    }
    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(bad(431, "Request Header Fields Too Large"));
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| bad(400, "Bad Request"))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut req = Req {
        method: method.to_string(),
        path: target.split('?').next().unwrap_or("").to_string(),
        headers,
        body: Vec::new(),
    };
    let chunked = req
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length = match req.header("content-length") {
        Some(v) => Some(v.parse::<usize>().map_err(|_| bad(400, "Bad Request"))?),
        None => None,
    };
    if length.is_some_and(|l| l > max_body) {
        return Err(bad(413, "Payload Too Large"));
    }
    if req
        .header("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    if chunked {
        req.body = read_chunked(reader, max_body)?;
    } else if let Some(len) = length {
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).map_err(|_| ReadError::Gone)?;
        req.body = body;
    }
    Ok(req)
}

fn read_chunked(
    reader: &mut BufReader<TcpStream>,
    max_body: usize,
) -> std::result::Result<Vec<u8>, ReadError> {
    let mut body = Vec::new();
    loop {
        let size_line = read_line(reader)?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| bad(400, "Bad Request"))?;
        if size == 0 {
            // Skip trailers up to the blank line.
            while !read_line(reader)?.is_empty() {}
            return Ok(body);
        }
        if body.len().saturating_add(size) > max_body {
            return Err(bad(413, "Payload Too Large"));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|_| ReadError::Gone)?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|_| ReadError::Gone)?;
        if &crlf != b"\r\n" {
            return Err(bad(400, "Bad Request"));
        }
    }
}

fn serve_connection(state: &State, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut stream = stream;
    let resp = match read_request(&mut reader, state.max_body) {
        Ok(req) => route(state, &req),
        Err(ReadError::Reply(r)) => r,
        Err(ReadError::Gone) => return,
    };
    let _ = write_response(&mut stream, &resp);
}

fn host_is_loopback(value: &str) -> bool {
    Url::parse(&format!("http://{value}")).is_some_and(|u| u.is_loopback())
}

/// DNS-rebinding defence: browsers always send `Origin`, and `Host` must name a loopback address.
fn origin_allowed(req: &Req) -> bool {
    if let Some(origin) = req.header("origin")
        && !Url::parse(origin).is_some_and(|u| u.is_loopback())
    {
        return false;
    }
    req.header("host").is_none_or(host_is_loopback)
}

fn bearer_allowed(state: &State, req: &Req) -> bool {
    let Some(expected) = &state.bearer_token else {
        return true;
    };
    let Some(header) = req.header("authorization") else {
        return false;
    };
    let Some(token) = header.strip_prefix("Bearer ") else {
        return false;
    };
    ct_eq(token.trim().as_bytes(), expected.as_bytes())
}

fn route(state: &State, req: &Req) -> Resp {
    if req.path != MCP_PATH {
        return Resp::status(404, "Not Found");
    }
    if !origin_allowed(req) {
        return Resp::status(403, "Forbidden");
    }
    if !bearer_allowed(state, req) {
        let mut r = Resp::status(401, "Unauthorized");
        r.headers.push(("WWW-Authenticate", "Bearer".into()));
        return r;
    }
    match req.method.as_str() {
        "POST" => post(state, req),
        "DELETE" => delete(state, req),
        _ => {
            let mut r = Resp::status(405, "Method Not Allowed");
            r.headers.push(("Allow", "POST, DELETE".into()));
            r
        }
    }
}

fn session_header(req: &Req) -> Option<&str> {
    req.header("mcp-session-id")
}

fn wants_sse_only(req: &Req) -> bool {
    req.header("accept")
        .is_some_and(|a| a.contains("text/event-stream") && !a.contains("application/json"))
}

fn post(state: &State, req: &Req) -> Resp {
    if !req
        .header("content-type")
        .is_none_or(|c| c.to_ascii_lowercase().contains("json"))
    {
        return Resp::status(415, "Unsupported Media Type");
    }
    if let Some(v) = req.header("mcp-protocol-version")
        && !SUPPORTED_VERSIONS.contains(&v)
    {
        return Resp::error(
            400,
            "Bad Request",
            INVALID_REQUEST,
            "unsupported MCP-Protocol-Version",
        );
    }
    let Ok(message) = serde_json::from_slice::<Value>(&req.body) else {
        return Resp::error(400, "Bad Request", PARSE_ERROR, "parse error");
    };
    if !message.is_object() {
        return Resp::error(
            400,
            "Bad Request",
            INVALID_REQUEST,
            "batches are not supported",
        );
    }
    let is_initialize = message.get("method").and_then(Value::as_str) == Some("initialize");
    let (conn, new_session) = if is_initialize {
        if lock(&state.sessions).len() >= MAX_SESSIONS {
            return Resp::status(503, "Service Unavailable");
        }
        (Arc::new(Connection::new()), true)
    } else {
        let Some(id) = session_header(req) else {
            return Resp::error(
                400,
                "Bad Request",
                INVALID_REQUEST,
                "missing Mcp-Session-Id",
            );
        };
        match lock(&state.sessions).get(id).cloned() {
            Some(c) => (c, false),
            None => return Resp::status(404, "Not Found"),
        }
    };
    let is_request =
        message.get("method").is_some() && message.get("id").is_some_and(|i| !i.is_null());
    let reply = state.server.handle(&conn, message);
    let Some(reply) = reply.filter(|_| is_request) else {
        return Resp::status(202, "Accepted");
    };
    let mut resp = if wants_sse_only(req) {
        Resp::sse(&reply)
    } else {
        Resp::json(200, "OK", &reply)
    };
    if new_session && reply.get("result").is_some() {
        let id = random_hex(&OsRng, 16);
        lock(&state.sessions).insert(id.clone(), conn);
        resp.headers.push(("Mcp-Session-Id", id));
    }
    resp
}

fn delete(state: &State, req: &Req) -> Resp {
    let Some(id) = session_header(req) else {
        return Resp::error(
            400,
            "Bad Request",
            INVALID_REQUEST,
            "missing Mcp-Session-Id",
        );
    };
    match lock(&state.sessions).remove(id) {
        Some(conn) => {
            conn.cancel_all();
            Resp::status(204, "No Content")
        }
        None => Resp::status(404, "Not Found"),
    }
}
