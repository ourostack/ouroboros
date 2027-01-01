//! The sense's HTTP/1.1 listener. It owns each connection's socket, so a Twilio Media Streams
//! websocket upgrade keeps its `TcpStream` and can be read and written from one polling loop.
//! Every plain request gets one response and the connection closes.

use ouro_sense_sdk::accept::finish_refusal;
use ouro_sense_sdk::polled;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_POLL: Duration = Duration::from_millis(10);
/// How long a stopping listener lets answers already being written go out. Chosen by the agent that
/// fixed ourostack/ouroboros#5939 on 31 December 2026; fairly sure: they are a few hundred bytes.
const LAST_ANSWERS: Duration = Duration::from_secs(1);

/// One parsed request. `body` holds at most the listener's body limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    /// The path and query, exactly as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// The first header named `name`, compared case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn query_param(&self, key: &str) -> Option<String> {
        let query = self.target.split_once('?')?.1;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    }

    /// Whether this is a websocket upgrade request.
    pub fn wants_websocket(&self) -> bool {
        self.method == "GET"
            && self
                .header("Upgrade")
                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
            && self.header("Sec-WebSocket-Key").is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn new(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            body,
        }
    }
}

/// What a connection turned out to be.
pub enum Incoming {
    /// A plain request; the listener writes the returned response and closes.
    Request(HttpRequest),
    /// A websocket upgrade: hand the original socket to the handler. `leftover` holds bytes
    /// read past the request head; parsing never duplicates the socket's handle.
    Upgrade {
        request: HttpRequest,
        leftover: Vec<u8>,
    },
}

/// Routes plain requests and websocket upgrades. Runs on the connection's own thread.
pub trait HttpService: Send + Sync + 'static {
    fn request(&self, req: HttpRequest) -> HttpResponse;
    fn upgrade(&self, req: HttpRequest, stream: TcpStream, leftover: Vec<u8>);
}

pub struct HttpListener {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Held once more for each request being answered.
    answering: Arc<()>,
    thread: Option<JoinHandle<()>>,
}

impl HttpListener {
    pub fn start(
        listen: &str,
        max_body: usize,
        service: Arc<dyn HttpService>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(listen)
            .map_err(|e| std::io::Error::other(format!("bind {listen}: {e}")))?;
        Self::start_on(listener, max_body, service)
    }

    pub(crate) fn start_on(
        listener: TcpListener,
        max_body: usize,
        service: Arc<dyn HttpService>,
    ) -> std::io::Result<Self> {
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let answering = Arc::new(());
        let answer = Arc::downgrade(&answering);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let service = Arc::clone(&service);
                        let answer = answer.upgrade();
                        std::thread::spawn(move || {
                            serve_connection(stream, max_body, &service, answer);
                        });
                    }
                    Err(_) => std::thread::sleep(ACCEPT_POLL),
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            answering,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let since = Instant::now();
        while Arc::strong_count(&self.answering) > 1 && since.elapsed() < LAST_ANSWERS {
            std::thread::sleep(ACCEPT_POLL);
        }
    }
}

/// `answer` is held until a plain request has its answer.
fn serve_connection(
    mut stream: TcpStream,
    max_body: usize,
    service: &Arc<dyn HttpService>,
    answer: Option<Arc<()>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    match read_request(&mut stream, max_body) {
        Ok(Incoming::Request(req)) => {
            let resp = service.request(req);
            let _ = write_response(&mut stream, &resp);
            // A body sent without a length was never read.
            if (400..500).contains(&resp.status) {
                finish_refusal(&stream);
            }
        }
        Ok(Incoming::Upgrade { request, leftover }) => {
            drop(answer);
            service.upgrade(request, stream, leftover);
        }
        Err(resp) => {
            let _ = write_response(&mut stream, &resp);
            finish_refusal(&stream);
        }
    }
}

/// Reads one request head and (for plain requests) its body. An error is the response to send.
pub fn read_request(stream: &mut TcpStream, max_body: usize) -> Result<Incoming, HttpResponse> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = find_head_end(&buf) {
            break i;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(HttpResponse::text(431, "request head too large"));
        }
        match read_some(stream, &mut chunk) {
            Ok(0) | Err(_) => return Err(HttpResponse::text(400, "incomplete request")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers);
    let (Ok(httparse::Status::Complete(_)), Some(method), Some(target)) =
        (parsed.parse(&buf[..head_end]), parsed.method, parsed.path)
    else {
        return Err(HttpResponse::text(400, "bad request"));
    };
    let mut request = HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        headers: parsed
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_string(),
                    String::from_utf8_lossy(h.value).into_owned(),
                )
            })
            .collect(),
        body: Vec::new(),
    };
    let leftover = buf[head_end..].to_vec();
    if request.wants_websocket() {
        return Ok(Incoming::Upgrade { request, leftover });
    }
    let length = match request.header("Content-Length").map(str::trim) {
        None => 0,
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| HttpResponse::text(400, "bad content-length"))?,
    };
    if length > max_body {
        return Err(HttpResponse::text(413, "payload too large"));
    }
    let mut body = leftover;
    body.truncate(length);
    while body.len() < length {
        match read_some(stream, &mut chunk) {
            Ok(0) | Err(_) => return Err(HttpResponse::text(400, "incomplete body")),
            Ok(n) => body.extend_from_slice(&chunk[..n.min(length - body.len())]),
        }
    }
    request.body = body;
    Ok(Incoming::Request(request))
}

/// Waits before it reads, because on Windows a socket whose read timed out isn't safe to read again,
/// and [`finish_refusal`] does.
fn read_some(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
    polled::wait(stream)?;
    stream.read(buf)
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

pub fn write_response(stream: &mut impl Write, resp: &HttpResponse) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        reason(resp.status),
        resp.content_type,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

fn reason(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}
