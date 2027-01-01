//! One WebSocket connection: reads frames into the hub and writes the hub's queued output.
//! One thread does both without ever blocking on a write: a client that stops reading only
//! slows its own output, and its cancels and other frames are still read and acted on.

#![deny(clippy::disallowed_methods)]

use crate::hub::Hub;
use crate::outbox::Outbox;
use ouro_sense_sdk::accept::finish_refusal;
use ouro_sense_sdk::polled::PolledStream;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error, HandshakeError, Message};

const POLL: Duration = Duration::from_millis(10);
/// The longest one write waits for a client that is not reading.
const WRITE_SLICE: Duration = Duration::from_millis(10);
/// Bytes handed to the socket per pass before reading again.
const BATCH_BYTES: usize = 256 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 4 * 1024 * 1024;

pub(crate) fn is_loopback_host(host: &str) -> bool {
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

pub(crate) fn origin_is_loopback(origin: &str) -> bool {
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
    let body = "loopback Host and Origin required";
    let mut resp = ErrorResponse::new(Some(body.into()));
    *resp.status_mut() = StatusCode::FORBIDDEN;
    resp.headers_mut()
        .insert("content-length", HeaderValue::from(body.len()));
    resp.headers_mut()
        .insert("connection", HeaderValue::from_static("close"));
    resp
}

pub(crate) fn serve(stream: Arc<TcpStream>, hub: &Hub) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    if crate::health::is_health_request(&stream) {
        crate::health::respond(&stream, hub);
        return;
    }
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let check_headers = |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        if !loopback_headers(req.headers().get("host"), req.headers().get("origin")) {
            return Err(forbidden());
        }
        Ok(response)
    };
    let polled = PolledStream::new(Arc::clone(&stream));
    let mut ws = match tungstenite::accept_hdr_with_config(polled, check_headers, Some(cfg)) {
        Ok(ws) => ws,
        Err(e) => {
            if let HandshakeError::Failure(Error::Http(_)) = e {
                finish_refusal(&stream);
            }
            return;
        }
    };
    let _ = ws.get_ref().get_ref().set_read_timeout(Some(POLL));
    let _ = ws.get_ref().get_ref().set_write_timeout(Some(WRITE_SLICE));
    let outbox = Outbox::new();
    let conn_id = hub.register_conn(Arc::clone(&outbox));
    // Frames the socket has not taken yet stay in tungstenite's buffer; new ones wait in the
    // outbox (where deltas merge) until it drains, so reading never waits on a slow client.
    let mut blocked = false;
    'run: loop {
        if blocked {
            match ws.flush() {
                Ok(()) => blocked = false,
                Err(e) if would_block(&e) => {}
                Err(_) => break 'run,
            }
        }
        let mut batch = 0;
        while !blocked && batch < BATCH_BYTES {
            let Some(frame) = outbox.pop() else { break };
            let Some(text) = frame.into_text() else {
                let _ = ws.close(None);
                let _ = ws.flush();
                break 'run;
            };
            batch += text.len();
            match ws.write(Message::text(text)) {
                Ok(()) => {}
                Err(e) if would_block(&e) => blocked = true,
                Err(_) => break 'run,
            }
        }
        if batch > 0 && !blocked {
            match ws.flush() {
                Ok(()) => {}
                Err(e) if would_block(&e) => blocked = true,
                Err(_) => break 'run,
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => hub.handle_text(conn_id, text.as_str()),
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(e) if would_block(&e) => {}
            Err(_) => break,
        }
    }
    hub.disconnect(conn_id);
}

/// A timeout or interruption is not a disconnect; try again on the next pass.
fn would_block(e: &Error) -> bool {
    matches!(e, Error::Io(io) if matches!(
        io.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    ))
}

/// A request is accepted only when its Host (if any) and Origin (if any) are loopback, so a
/// web page cannot reach the sense through DNS rebinding or a cross-site request.
pub(crate) fn loopback_headers(host: Option<&HeaderValue>, origin: Option<&HeaderValue>) -> bool {
    let host_ok = host.is_none_or(|h| h.to_str().is_ok_and(is_loopback_host));
    let origin_ok = origin.is_none_or(|o| o.to_str().is_ok_and(origin_is_loopback));
    host_ok && origin_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn interrupted_reads_are_not_closed_connections() {
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
            ErrorKind::Interrupted,
        ] {
            assert!(would_block(&Error::Io(kind.into())));
        }
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
        ] {
            assert!(!would_block(&Error::Io(kind.into())));
        }
        assert!(!would_block(&Error::ConnectionClosed));
        assert!(!would_block(&Error::AlreadyClosed));
    }
}
