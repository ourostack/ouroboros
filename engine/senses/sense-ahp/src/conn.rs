//! One WebSocket connection: reads frames into the hub and writes the hub's queued output.

use crate::hub::{Hub, Out};
use std::net::TcpStream;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error, Message};

const POLL: Duration = Duration::from_millis(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 4 * 1024 * 1024;

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim();
    if bare.is_empty()
        || bare.contains('@')
        || bare.contains('/')
        || bare.contains('\\')
        || bare.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    if let Some(rest) = bare.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr != "::1" {
            return false;
        }
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok());
    }
    let (name, port_ok) = match bare.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().is_ok()),
        None => (bare, true),
    };
    port_ok
        && (name.eq_ignore_ascii_case("localhost")
            || name
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|ip| ip.is_loopback()))
}

fn origin_is_loopback(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.contains('@') || origin.contains('?') || origin.contains('#') {
        return false;
    }
    let Some(stripped) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .or_else(|| origin.strip_prefix("ws://"))
        .or_else(|| origin.strip_prefix("wss://"))
    else {
        return false;
    };
    let (authority, rest) = match stripped.split_once('/') {
        Some((a, r)) => (a, r),
        None => (stripped, ""),
    };
    rest.is_empty() && is_loopback_host(authority)
}

fn forbidden() -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some("loopback Host and Origin required".into()));
    *resp.status_mut() = StatusCode::FORBIDDEN;
    resp
}

pub(crate) fn serve(stream: TcpStream, hub: &Hub) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let check_headers = |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        if let Some(host) = req.headers().get("host") {
            let Ok(h) = host.to_str() else {
                return Err(forbidden());
            };
            if !is_loopback_host(h) {
                return Err(forbidden());
            }
        }
        if let Some(origin) = req.headers().get("origin") {
            let Ok(o) = origin.to_str() else {
                return Err(forbidden());
            };
            if !origin_is_loopback(o) {
                return Err(forbidden());
            }
        }
        Ok(response)
    };
    let Ok(mut ws) = tungstenite::accept_hdr_with_config(stream, check_headers, Some(cfg)) else {
        return;
    };
    let _ = ws.get_ref().set_read_timeout(Some(POLL));
    let (tx, rx) = mpsc::channel();
    let conn_id = hub.register_conn(tx);
    'run: loop {
        loop {
            match rx.try_recv() {
                Ok(Out::Text(line)) => {
                    if ws.send(Message::text(line)).is_err() {
                        break 'run;
                    }
                }
                Ok(Out::Close) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    break 'run;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'run,
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => hub.handle_text(conn_id, text.as_str()),
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let _ = ws.flush();
            }
            Err(_) => break,
        }
    }
    hub.disconnect(conn_id);
}
