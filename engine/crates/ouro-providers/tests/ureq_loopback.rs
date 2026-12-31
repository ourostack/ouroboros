//! Proves the real transport streams: a std TcpListener serves a chunked SSE body in two parts
//! and will not send the second until the client has consumed the first event.

use crate::common::*;
use ouro_core::exec::{CancelToken, ModelError, ModelEvent, ModelExecutor, StopReason};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, HttpRequest, HttpTransport, TransportConfig,
    TransportError, UreqTransport,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const FAILSAFE: Duration = Duration::from_secs(10);

fn read_request(stream: &mut TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 1024];
    let (head_end, content_length) = loop {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "client closed early");
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..pos]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            break (pos + 4, len);
        }
    };
    while data.len() < head_end + content_length {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "client closed mid-body");
        data.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn chunk(s: &str) -> String {
    format!("{:x}\r\n{s}\r\n", s.len())
}

fn start_server<F>(handler: F) -> (u16, thread::JoinHandle<String>)
where
    F: FnOnce(&mut TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        handler(&mut stream);
        request
    });
    (port, handle)
}

#[test]
fn sse_body_is_streamed_incrementally_over_real_http() {
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let (seen_tx, seen_rx) = mpsc::channel::<bool>();
    let (port, server) = start_server(move |s| {
        s.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
        )
        .unwrap();
        let first = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"first\"}}\n\n";
        s.write_all(chunk(first).as_bytes()).unwrap();
        s.flush().unwrap();
        // The second half is withheld until the client confirms it already has "first".
        let acked = ack_rx.recv_timeout(FAILSAFE).is_ok();
        seen_tx.send(acked).unwrap();
        let rest = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" second\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
        s.write_all(chunk(rest).as_bytes()).unwrap();
        s.write_all(b"0\r\n\r\n").unwrap();
        s.flush().unwrap();
    });

    let transport = Arc::new(UreqTransport::new(&TransportConfig::default()));
    let provider = AnthropicProvider::new(
        AnthropicConfig::new("test-key").with_base_url(format!("http://127.0.0.1:{port}")),
        transport,
    );
    let mut stream = provider
        .complete(&req("claude-test"), &CancelToken::new())
        .unwrap();
    assert_eq!(
        stream.next().unwrap().unwrap(),
        ModelEvent::TextDelta("first".into())
    );
    ack_tx.send(()).unwrap();
    let rest: Vec<_> = stream.collect::<Result<_, _>>().unwrap();
    assert_eq!(rest[0], ModelEvent::TextDelta(" second".into()));
    assert_eq!(rest.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));

    assert!(
        seen_rx.recv().unwrap(),
        "client never read the first event before the body ended"
    );
    let request = server.join().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("post /v1/messages http/1.1"));
    assert!(request.contains("x-api-key: test-key"));
    assert!(request.contains("\"stream\":true"));
}

#[test]
fn http_error_status_and_body_are_mapped_over_real_http() {
    let (port, server) = start_server(|s| {
        let body = "{\"error\":{\"message\":\"slow down\"}}";
        write!(
            s,
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 3\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let provider = AnthropicProvider::new(
        AnthropicConfig::new("test-key").with_base_url(format!("http://127.0.0.1:{port}")),
        Arc::new(UreqTransport::default()),
    );
    assert_eq!(
        fail(&provider, &req("m")),
        ModelError::RateLimited {
            retry_after_ms: Some(3000)
        }
    );
    server.join().unwrap();
}

#[test]
fn refused_connection_and_silent_server_are_transport_errors() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let t = UreqTransport::new(&TransportConfig {
        connect_timeout_ms: 2_000,
        ..TransportConfig::default()
    });
    let err = t.send(HttpRequest::get(
        &format!("http://127.0.0.1:{port}/"),
        vec![],
    ));
    assert!(matches!(
        err,
        Err(TransportError::Connect(_) | TransportError::Io(_) | TransportError::Timeout(_))
    ));

    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (port, server) = start_server(move |_| {
        let _ = release_rx.recv_timeout(FAILSAFE);
    });
    let t = UreqTransport::new(&TransportConfig {
        read_timeout_ms: 150,
        ..TransportConfig::default()
    });
    let err = t.send(HttpRequest::get(
        &format!("http://127.0.0.1:{port}/"),
        vec![],
    ));
    assert!(
        matches!(err, Err(TransportError::Timeout(_))),
        "{:?}",
        err.err()
    );
    release_tx.send(()).unwrap();
    server.join().unwrap();
}

/// A reused connection had no read timeout, so on 2026-12-24 a provider could stay silent for
/// 126 s, and one that never answered would have held its turn for good.
#[test]
fn a_silent_server_times_out_on_every_request_not_only_the_first() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        read_request(&mut first);
        // A healthy reply may take longer than the old 150 ms test budget (#5119).
        thread::sleep(Duration::from_millis(250));
        first
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 4\r\n\r\nbusy")
            .unwrap();
        // Silent from here on, whichever connection the next request comes on.
        // #5119, 2026-12-29: outlast the ten-second read budget, not the healthy first reply.
        let _ = release_rx.recv_timeout(FAILSAFE * 3);
    });
    let t = UreqTransport::new(&TransportConfig {
        read_timeout_ms: 10_000,
        ..TransportConfig::default()
    });
    let send = || t.send(HttpRequest::get(&url, vec![]));
    assert_eq!(send().unwrap().read_body_capped(64), "busy");
    let err = send().err();
    assert!(matches!(err, Some(TransportError::Timeout(_))), "{err:?}");
    release_tx.send(()).unwrap();
    server.join().unwrap();
}
