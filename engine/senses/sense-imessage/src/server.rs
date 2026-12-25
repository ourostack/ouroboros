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

fn format_webhook_rejection_log(method: &str, rejection: &WebhookRejection) -> String {
    let event = TelemetryEvent::new(
        "sense_imessage",
        "webhook_rejected",
        Level::Warn,
        rejection.at_ms,
    )
    .attr("method", method)
    .attr("status", rejection.status)
    .attr("path", rejection.path.as_str())
    .attr("reason", rejection.reason.as_str());
    serde_json::to_string(&event).unwrap_or_else(|_| {
        format!(
            r#"{{"component":"sense_imessage","name":"webhook_rejected","level":"warn","ts_ms":{},"attrs":{{"status":{}}}}}"#,
            rejection.at_ms, rejection.status
        )
    })
}

fn record_and_log_webhook_rejection(
    send_health: &SendHealth,
    method: &str,
    status: u16,
    path: &str,
    reason: &str,
) {
    let rejection = send_health.record_webhook_rejection(now_ms(), status, path, reason);
    eprintln!("{}", format_webhook_rejection_log(method, &rejection));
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
    if *req.method() != Method::Post || !is_webhook_path(path) {
        let reason = if *req.method() != Method::Post {
            format!("unsupported method {method_str}")
        } else {
            "unknown webhook path".to_string()
        };
        record_and_log_webhook_rejection(send_health, &method_str, 404, path, &reason);
        let _ = req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
        return;
    }
    if req.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let secret = extract_webhook_secret(&req, &url_str);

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
        record_and_log_webhook_rejection(send_health, &method_str, 401, path, reason);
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
        let rej = health.record_webhook_rejection(
            42_000,
            404,
            "/wrong?password=bb-pass-topsecret&secret=wrong-sec&ouroWebhook=wrong-legacy",
            "unknown webhook path",
        );
        let line = format_webhook_rejection_log("POST", &rej);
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
    }
}
