#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_mcp::{CallContext, ChangeKind, McpServer, ServerBackend, ToolCallResult, ToolSpec};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct TestBackend {
    pub extra_tools: Mutex<Vec<ToolSpec>>,
    changes: Mutex<Option<Receiver<ChangeKind>>>,
    pub change_tx: Sender<ChangeKind>,
}

impl TestBackend {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = channel();
        Arc::new(Self {
            extra_tools: Mutex::new(Vec::new()),
            changes: Mutex::new(Some(rx)),
            change_tx: tx,
        })
    }
}

impl ServerBackend for TestBackend {
    fn server_info(&self) -> (String, String) {
        ("test-server".into(), "9.9.9".into())
    }

    fn instructions(&self) -> Option<String> {
        Some("be nice".into())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = vec![
            ToolSpec::new(
                "echo",
                "Echo text",
                json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            )
            .with_annotations(json!({"readOnlyHint": true})),
            ToolSpec::new("wipe", "Delete things", json!({"type":"object"}))
                .with_annotations(json!({"destructiveHint": true})),
            ToolSpec::new("save", "Write things", json!({"type":"object"})),
            ToolSpec::new("fail", "Always errors", json!({"type":"object"})),
            ToolSpec::new("slow", "Waits for cancel", json!({"type":"object"})),
        ];
        tools.extend(self.extra_tools.lock().unwrap().iter().cloned());
        tools
    }

    fn call_tool(&self, name: &str, arguments: Value, ctx: &CallContext) -> ToolCallResult {
        match name {
            "echo" => ToolCallResult::text(arguments["text"].as_str().unwrap_or("").to_string()),
            "fail" => ToolCallResult::error("it broke"),
            "slow" => {
                for _ in 0..400 {
                    if ctx.cancel.is_cancelled() {
                        return ToolCallResult::error("cancelled");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                ToolCallResult::text("finished")
            }
            other => ToolCallResult::text(format!("ran {other}")),
        }
    }

    fn take_changes(&self) -> Option<Receiver<ChangeKind>> {
        self.changes.lock().unwrap().take()
    }
}

pub fn server(backend: Arc<TestBackend>) -> Arc<McpServer> {
    McpServer::new(backend)
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    pub fn form(&self) -> Vec<(String, String)> {
        self.body
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_string(), decode(v)))
            .collect()
    }

    pub fn field(&self, name: &str) -> Option<String> {
        self.form()
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}

fn decode(v: &str) -> String {
    let bytes = v.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Written one at a time with a flush between, so streams arrive in pieces.
    pub chunks: Vec<String>,
}

impl Response {
    pub fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            chunks: vec![value.to_string()],
        }
    }

    pub fn sse(chunks: &[&str]) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "text/event-stream".into())],
            chunks: chunks.iter().map(|c| (*c).to_string()).collect(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            chunks: Vec::new(),
        }
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

/// A scripted HTTP/1.1 server, independent of the crate's own HTTP code.
pub struct Script {
    pub addr: String,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

impl Script {
    pub fn start(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Script {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    if let Some(req) = read_request(&stream) {
                        let resp = handler(&req);
                        log.lock().unwrap().push(req);
                        write_response(stream, resp);
                    }
                });
            }
        });
        Script { addr, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn seen(&self) -> Vec<(String, String)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.method.clone(), r.path.clone()))
            .collect()
    }

    pub fn count(&self, method: &str) -> usize {
        self.seen().iter().filter(|(m, _)| m == method).count()
    }

    pub fn with_requests<T>(&self, f: impl FnOnce(&[Request]) -> T) -> T {
        f(&self.requests.lock().unwrap())
    }
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn write_response(mut stream: TcpStream, resp: Response) {
    let streaming = resp
        .headers
        .iter()
        .any(|(_, v)| v.starts_with("text/event-stream"));
    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", resp.status);
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !streaming {
        let len: usize = resp.chunks.iter().map(String::len).sum();
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    for c in resp.chunks {
        let _ = stream.write_all(c.as_bytes());
        let _ = stream.flush();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A canned `initialize` response.
pub fn init_result(id: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{
        "protocolVersion":"2025-11-25",
        "capabilities":{"tools":{"listChanged":true}},
        "serverInfo":{"name":"scripted","version":"1"}}})
}
