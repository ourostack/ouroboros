//! HTTP listener for BlueBubbles webhooks (`POST /webhook`, `POST /bluebubbles-webhook`,
//! `POST /`) and health (`GET /health`). Enforces body cap before parse.

use crate::health::{SendHealth, WebhookRejection};
use crate::webhook::{Message, Reply, Webhook};
use ouro_sense_sdk::now_ms;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server, StatusCode};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

type FileJob = (tiny_http::Request, Message, Arc<Webhook>);

pub struct WebhookServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    pub(super) file_jobs: Sender<FileJob>,
}

impl WebhookServer {
    pub fn start(
        listen: &str,
        webhook: Arc<Webhook>,
        send_health: Arc<SendHealth>,
    ) -> std::io::Result<Self> {
        let server = Server::http(listen)
            .map_err(|e| std::io::Error::other(format!("bind {listen}: {e}")))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| std::io::Error::other("listener has no IP address"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        // Messages with files have a thread of their own, so a slow download holds up only those.
        // Only queued work owns the webhook. An idle worker may outlive stop() and would
        // otherwise keep the old client and its delivery lock alive across a restart.
        let (files, waiting) = channel::<FileJob>();
        #[cfg(test)]
        let file_jobs = files.clone();
        let health = Arc::clone(&send_health);
        std::thread::spawn(move || {
            for (req, message, fetcher) in waiting {
                answer(req, fetcher.hand_over(message), &health);
            }
        });
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(100)) {
                    Ok(Some(req)) => serve_one(req, &webhook, &send_health, &files),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
            #[cfg(test)]
            file_jobs,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(mut self) {
        #[cfg(test)]
        drop(self.file_jobs);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn is_webhook_path(path: &str) -> bool {
    matches!(path, "/webhook" | "/" | "/bluebubbles-webhook")
}

fn extract_webhook_secret(req: &tiny_http::Request, url_str: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| {
            (h.field.equiv("X-BlueBubbles-Secret") || h.field.equiv("X-Ouro-Webhook-Secret"))
                && !h.value.as_str().is_empty()
        })
        .map(|h| h.value.as_str().to_string())
        .or_else(|| extract_query_secret(url_str))
}

fn extract_query_secret(url_str: &str) -> Option<String> {
    query_param(url_str, "secret")
        .filter(|v| !v.is_empty())
        .or_else(|| query_param(url_str, "ouroWebhook").filter(|v| !v.is_empty()))
}

/// Whether a refused request is BlueBubbles' own, set up wrong, and not another program's that
/// found this port. BlueBubbles posts `{"type": ..., "data": ...}`, and its URL carries a secret.
fn is_from_bluebubbles(secret: Option<&str>, body: &[u8]) -> bool {
    secret.is_some()
        || serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|event| event["type"].is_string() && event.get("data").is_some())
}

/// Who sent a request, for the log.
struct Caller {
    method: String,
    user_agent: String,
    peer: String,
}

impl Caller {
    fn of(req: &tiny_http::Request, send_health: &SendHealth) -> Self {
        let user_agent = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("User-Agent"))
            .map_or("", |h| h.value.as_str());
        Self {
            method: req.method().to_string(),
            user_agent: send_health.redact(user_agent, "none given"),
            peer: req
                .remote_addr()
                .map_or_else(|| "unknown".into(), ToString::to_string),
        }
    }
}

fn format_refusal_log(
    name: &str,
    level: Level,
    caller: &Caller,
    rejection: &WebhookRejection,
) -> String {
    let event = TelemetryEvent::new("sense_imessage", name, level, rejection.at_ms)
        .attr("method", caller.method.as_str())
        .attr("status", rejection.status)
        .attr("path", rejection.path.as_str())
        .attr("reason", rejection.reason.as_str())
        .attr("user_agent", caller.user_agent.as_str())
        .attr("peer", caller.peer.as_str());
    serde_json::to_string(&event).unwrap_or_else(|_| {
        format!(
            r#"{{"component":"sense_imessage","name":"{name}","ts_ms":{},"attrs":{{"status":{}}}}}"#,
            rejection.at_ms, rejection.status
        )
    })
}

/// The log line for a refused request, which counts against iMessage only when it is BlueBubbles'
/// own.
fn note_refusal(
    send_health: &SendHealth,
    req: &tiny_http::Request,
    status: u16,
    path: &str,
    reason: &str,
    from_bluebubbles: bool,
) -> String {
    let rejection = send_health.webhook_rejection(now_ms(), status, path, reason);
    let (name, level) = if from_bluebubbles {
        send_health.record_webhook_rejection(rejection.clone());
        ("webhook_rejected", Level::Warn)
    } else {
        ("stray_request", Level::Info)
    };
    format_refusal_log(name, level, &Caller::of(req, send_health), &rejection)
}

/// The request's body, or `None` when it can't be read. One byte over the cap shows it is too big.
fn read_body(req: &mut tiny_http::Request) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let limit = (MAX_BODY_BYTES as u64).saturating_add(1);
    req.as_reader().take(limit).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn serve_one(
    mut req: tiny_http::Request,
    webhook: &Arc<Webhook>,
    send_health: &SendHealth,
    files: &Sender<FileJob>,
) {
    let url_str = req.url().to_string();
    let method_str = req.method().to_string();
    let path = url_str.split(['?', '#']).next().unwrap_or("");
    if path == "/health" && *req.method() == Method::Get {
        let snapshot = send_health.snapshot();
        let status = if snapshot.ok { 200 } else { 503 };
        let body = serde_json::to_string(&snapshot).unwrap_or_else(|_| {
            format!(
                r#"{{"ok":{},"consecutive_send_failures":{},"last_success_ms":null,"last_inbound_ms":null,"rejected_webhooks":{}}}"#,
                snapshot.ok, snapshot.consecutive_send_failures, snapshot.rejected_webhooks
            )
        });
        let mut resp = Response::from_string(body).with_status_code(StatusCode(status));
        if let Ok(h) = Header::from_bytes("Content-Type", "application/json") {
            resp = resp.with_header(h);
        }
        let _ = req.respond(resp);
        return;
    }
    let secret = extract_webhook_secret(&req, &url_str);
    let is_post = *req.method() == Method::Post;
    if !is_post || !is_webhook_path(path) {
        let reason = if is_post {
            "unknown webhook path".to_string()
        } else {
            format!("unsupported method {method_str}")
        };
        let from_bluebubbles = is_post
            && is_from_bluebubbles(secret.as_deref(), &read_body(&mut req).unwrap_or_default());
        let line = note_refusal(send_health, &req, 404, path, &reason, from_bluebubbles);
        eprintln!("{line}");
        let _ = req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
        return;
    }
    if req.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let Some(buf) = read_body(&mut req) else {
        let _ = req.respond(Response::from_string("bad request").with_status_code(StatusCode(400)));
        return;
    };
    if buf.len() > MAX_BODY_BYTES {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let reply = match webhook.open(secret.as_deref(), &buf) {
        Ok(message) if message.has_files() => {
            let _ = files.send((req, message, Arc::clone(webhook)));
            return;
        }
        Ok(message) => webhook.hand_over(message),
        Err(reply) => reply,
    };
    if reply.status == 401 {
        let reason = if secret.is_none() {
            "missing webhook secret"
        } else {
            "invalid webhook secret"
        };
        let from_bluebubbles = is_from_bluebubbles(secret.as_deref(), &buf);
        let line = note_refusal(send_health, &req, 401, path, reason, from_bluebubbles);
        eprintln!("{line}");
    }
    answer(req, reply, send_health);
}

fn answer(req: tiny_http::Request, reply: Reply, send_health: &SendHealth) {
    if reply.status == 200 {
        send_health.record_inbound_ok(now_ms());
    }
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
    let query = query.split('#').next().unwrap_or(query);
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Write;
    use std::net::TcpStream;

    #[test]
    fn accepts_expected_webhook_paths_only() {
        assert!(is_webhook_path("/webhook"));
        assert!(is_webhook_path("/"));
        assert!(is_webhook_path("/bluebubbles-webhook"));
        assert!(!is_webhook_path("/bluebubbles-webhook/extra"));
        assert!(!is_webhook_path("/health"));
        assert!(!is_webhook_path("/unknown"));
        assert!(!is_webhook_path(""));
    }

    #[test]
    fn extracts_query_secret_and_legacy_ourowebhook() {
        assert_eq!(
            extract_query_secret("/bluebubbles-webhook?password=bb&ouroWebhook=legacy-123"),
            Some("legacy-123".to_string())
        );
        assert_eq!(
            extract_query_secret("/webhook?secret=modern-456&ouroWebhook=legacy-123"),
            Some("modern-456".to_string())
        );
        assert_eq!(
            extract_query_secret("/bluebubbles-webhook?secret=&ouroWebhook=legacy-123"),
            Some("legacy-123".to_string())
        );
        assert_eq!(
            extract_query_secret("/bluebubbles-webhook?password=bb"),
            None
        );
    }

    #[test]
    fn webhook_rejection_log_is_structured_json_without_secrets() {
        let health = SendHealth::new();
        health.register_secret("bb-pass-topsecret");
        health.register_secret("hook-secret-topsecret");
        let rej = health.webhook_rejection(
            42_000,
            404,
            "/wrong?password=bb-pass-topsecret&secret=wrong-sec&ouroWebhook=wrong-legacy",
            "unknown webhook path",
        );
        let caller = Caller {
            method: "POST".into(),
            user_agent: health.redact("curl/8 password=bb-pass-topsecret", "none given"),
            peer: "127.0.0.1:50000".into(),
        };
        let line = format_refusal_log("webhook_rejected", Level::Warn, &caller, &rej);
        assert!(!line.contains("bb-pass-topsecret"));
        assert!(!line.contains("hook-secret-topsecret"));
        assert!(!line.contains("wrong-sec"));
        assert!(!line.contains("wrong-legacy"));

        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["component"], "sense_imessage");
        assert_eq!(parsed["name"], "webhook_rejected");
        assert_eq!(parsed["level"], "warn");
        assert_eq!(parsed["ts_ms"], 42_000);
        assert_eq!(parsed["attrs"]["method"], "POST");
        assert_eq!(parsed["attrs"]["status"], 404);
        assert_eq!(parsed["attrs"]["path"], "/wrong");
        assert_eq!(parsed["attrs"]["reason"], "unknown webhook path");
        assert_eq!(parsed["attrs"]["user_agent"], "curl/8 password=[REDACTED]");
        assert_eq!(parsed["attrs"]["peer"], "127.0.0.1:50000");
    }

    #[test]
    fn a_refused_request_is_logged_with_who_sent_it() {
        let health = SendHealth::new();
        health.register_secret("hook-secret-topsecret");
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(server.server_addr().to_ip().unwrap()).unwrap();
        client
            .write_all(
                b"POST /elsewhere HTTP/1.1\r\nHost: localhost\r\n\
                  User-Agent: stray/1.0 hook-secret-topsecret\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
        let req = server
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .unwrap();
        let peer = client.local_addr().unwrap().to_string();

        for (from_bluebubbles, name, level, counted) in [
            (false, "stray_request", "info", 0),
            (true, "webhook_rejected", "warn", 1),
        ] {
            let line = note_refusal(
                &health,
                &req,
                404,
                "/elsewhere",
                "unknown webhook path",
                from_bluebubbles,
            );
            assert!(!line.contains("hook-secret-topsecret"));
            let event: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["name"], name);
            assert_eq!(event["level"], level);
            assert_eq!(event["attrs"]["method"], "POST");
            assert_eq!(event["attrs"]["path"], "/elsewhere");
            assert_eq!(event["attrs"]["user_agent"], "stray/1.0 [REDACTED]");
            assert_eq!(event["attrs"]["peer"], peer);
            assert_eq!(health.snapshot().rejected_webhooks, counted);
        }
    }
}
