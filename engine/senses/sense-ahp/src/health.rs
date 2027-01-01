//! `GET /health` on the AHP port: one JSON object saying whether the sense can serve the
//! Copilot app right now, answered on the same loopback listener as the WebSocket so a probe
//! needs no second port. 200 when `ok`, 503 when not, with `problem` saying why.

#![deny(clippy::disallowed_methods)]

use crate::conn::loopback_headers;
use crate::hub::Hub;
use ouro_sense_sdk::{accept::finish_refusal, polled};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::http::HeaderValue;

/// The longest request head read for a health check.
const MAX_HEAD: usize = 8 * 1024;
const PATH: &str = "/health";

/// Whether the connection's first request is `GET /health` (looked at without consuming it,
/// so anything else is still a WebSocket handshake).
pub(crate) fn is_health_request(stream: &TcpStream) -> bool {
    let want = format!("GET {PATH}");
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 64];
    loop {
        let n = match polled::wait(stream).and_then(|_| stream.peek(&mut buf)) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted && Instant::now() < deadline => {
                continue;
            }
            Err(_) => return false,
        };
        let seen = &buf[..n];
        let line_done = seen.contains(&b'\n') || n == buf.len();
        if n > want.len() || line_done {
            return seen.starts_with(want.as_bytes())
                && matches!(seen.get(want.len()), Some(b' ' | b'?'));
        }
        if !want.as_bytes().starts_with(seen) || Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Reads the request head and answers it: the health report, 403 when its Host or Origin
/// is not loopback, or 431 when it is too long.
pub(crate) fn respond(stream: &TcpStream, hub: &Hub) {
    let head = match read_head(stream) {
        Head::Read(head) => head,
        Head::TooLong => {
            let problem = r#"{"ok":false,"problem":"the request head is over 8 KiB"}"#;
            return refuse(stream, "431 Request Header Fields Too Large", problem);
        }
        Head::Broken => return,
    };
    let header = |name: &str| -> Option<HeaderValue> {
        head.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| HeaderValue::from_str(v.trim()).ok())
                .flatten()
        })
    };
    if !loopback_headers(header("host").as_ref(), header("origin").as_ref()) {
        let problem = r#"{"ok":false,"problem":"loopback Host and Origin required"}"#;
        return refuse(stream, "403 Forbidden", problem);
    }
    let (ok, report) = hub.health();
    let status = if ok {
        "200 OK"
    } else {
        "503 Service Unavailable"
    };
    answer(stream, status, &report.to_string());
}

fn refuse(stream: &TcpStream, status: &str, body: &str) {
    answer(stream, status, body);
    finish_refusal(stream);
}

fn answer(mut stream: &TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

enum Head {
    Read(String),
    TooLong,
    /// It ended early, stalled or isn't text.
    Broken,
}

/// The request line and headers, up to the blank line that ends them.
fn read_head(mut stream: &TcpStream) -> Head {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && !head.ends_with(b"\n\n") {
        if head.len() >= MAX_HEAD {
            return Head::TooLong;
        }
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => return Head::Broken,
        }
    }
    String::from_utf8(head).map_or(Head::Broken, Head::Read)
}
