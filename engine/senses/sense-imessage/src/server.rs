//! HTTP listener for BlueBubbles webhooks (`POST /webhook`). Enforces body cap before parse.

use crate::webhook::Webhook;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server, StatusCode};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

pub struct WebhookServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WebhookServer {
    pub fn start(listen: &str, webhook: Arc<Webhook>) -> std::io::Result<Self> {
        let server = Server::http(listen)
            .map_err(|e| std::io::Error::other(format!("bind {listen}: {e}")))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| std::io::Error::other("listener has no IP address"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(100)) {
                    Ok(Some(req)) => serve_one(req, &webhook),
                    Ok(None) => {}
                    Err(_) => break,
                }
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

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve_one(mut req: tiny_http::Request, webhook: &Webhook) {
    let url_str = req.url().to_string();
    let path = url_str.split('?').next().unwrap_or("");
    if path == "/health" && *req.method() == Method::Get {
        let _ = req.respond(Response::from_string("ok").with_status_code(StatusCode(200)));
        return;
    }
    if *req.method() != Method::Post || (path != "/webhook" && path != "/") {
        let _ = req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
        return;
    }
    if req.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let secret = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-BlueBubbles-Secret") || h.field.equiv("X-Ouro-Webhook-Secret"))
        .map(|h| h.value.as_str().to_string())
        .or_else(|| query_param(&url_str, "secret"));

    let mut buf = Vec::new();
    let limit = (MAX_BODY_BYTES as u64).saturating_add(1);
    if req.as_reader().take(limit).read_to_end(&mut buf).is_err() {
        let _ = req.respond(Response::from_string("bad request").with_status_code(StatusCode(400)));
        return;
    }
    if buf.len() > MAX_BODY_BYTES {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let reply = webhook.handle(secret.as_deref(), &buf);
    let mut resp = Response::from_string(reply.body).with_status_code(StatusCode(reply.status));
    if let Some(sec) = reply.retry_after
        && let Ok(h) = Header::from_bytes("Retry-After", sec.to_string())
    {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

fn query_param(url_str: &str, key: &str) -> Option<String> {
    let query = url_str.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v.to_string());
        }
    }
    None
}
