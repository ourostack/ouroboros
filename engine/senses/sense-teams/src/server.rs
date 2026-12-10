//! The HTTP listener in front of [`Webhook`] (`POST /api/messages`) and health (`GET /health`).

use crate::health::SendHealth;
use crate::webhook::{MESSAGES_PATH, Reply, Webhook};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server};

const HEALTH_PATH: &str = "/health";
const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;

pub struct WebhookServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WebhookServer {
    pub fn start(
        listen: &str,
        webhook: Arc<Webhook>,
        send_health: Arc<SendHealth>,
    ) -> std::io::Result<Self> {
        let server = Server::http(listen).map_err(|e| std::io::Error::other(e.to_string()))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| std::io::Error::other("listener is not an IP socket"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    respond(
                        request,
                        &Reply {
                            status: 503,
                            body: None,
                            retry_after_secs: Some(2),
                        },
                    );
                    continue;
                }
                let webhook = Arc::clone(&webhook);
                let send_health = Arc::clone(&send_health);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    serve(request, &webhook, &send_health);
                    active.fetch_sub(1, Ordering::SeqCst);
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

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve(mut request: Request, webhook: &Webhook, send_health: &SendHealth) {
    let path = request.url().split('?').next().unwrap_or("").to_string();
    if path == HEALTH_PATH {
        let reply = if *request.method() == Method::Get {
            let snapshot = send_health.snapshot();
            let status = if snapshot.ok { 200 } else { 503 };
            let body = serde_json::to_string(&snapshot).unwrap_or_else(|_| {
                format!(
                    r#"{{"ok":{},"consecutive_send_failures":{},"last_success_ms":null}}"#,
                    snapshot.ok, snapshot.consecutive_send_failures
                )
            });
            Reply {
                status,
                body: Some(body),
                retry_after_secs: None,
            }
        } else {
            plain(405)
        };
        respond(request, &reply);
        return;
    }
    let reply = if path != MESSAGES_PATH {
        plain(404)
    } else if *request.method() != Method::Post {
        plain(405)
    } else if request.body_length().is_some_and(|n| n > MAX_BODY) {
        plain(413)
    } else {
        let auth = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .map(|h| h.value.as_str().to_string());
        let mut body = Vec::new();
        let read = request
            .as_reader()
            .take(u64::try_from(MAX_BODY).unwrap_or(u64::MAX) + 1)
            .read_to_end(&mut body);
        match read {
            Ok(_) => webhook.handle(auth.as_deref(), &body),
            Err(_) => plain(400),
        }
    };
    respond(request, &reply);
}

fn plain(status: u16) -> Reply {
    Reply {
        status,
        body: None,
        retry_after_secs: None,
    }
}

fn respond(request: Request, reply: &Reply) {
    let mut response = Response::from_string(reply.body.clone().unwrap_or_default())
        .with_status_code(reply.status);
    if reply.body.is_some()
        && let Ok(h) = Header::from_bytes("Content-Type", "application/json")
    {
        response = response.with_header(h);
    }
    if let Some(secs) = reply.retry_after_secs
        && let Ok(h) = Header::from_bytes("Retry-After", secs.to_string())
    {
        response = response.with_header(h);
    }
    let _ = request.respond(response);
}
