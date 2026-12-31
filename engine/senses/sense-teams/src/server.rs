//! The HTTP listener in front of [`Webhook`] (`POST /api/messages`) and health (`GET /health`).
//!
//! `/health` answers callers on this machine only: the webhook port faces the internet through
//! the bot's public endpoint, so a request from another host, through a proxy, or from a web
//! page gets `403` instead of the report. Every webhook delivery (a `POST`) the sense turns
//! away is counted, with its path and reason scrubbed of secrets, so the report says why Teams
//! is not getting through.

use crate::health::HealthSources;
use crate::webhook::{MESSAGES_PATH, Reply, Webhook};
use ouro_sense_sdk::now_ms;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(not(target_os = "macos"))]
use tiny_http::{Header, Method, Request, Response, Server};
#[cfg(target_os = "macos")]
use tiny_http_fork::{
    Header, Listener, Method, Request, Response, Server, SslContextWrap, util::TaskPool,
};

const STOP_POLL: Duration = Duration::from_millis(100);
const HEALTH_PATH: &str = "/health";
/// The header the daemon's probe of this machine's public address carries its nonce in.
const PROBE_HEADER: &str = "X-Ouro-Probe";
const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;
const LOCAL_ONLY: &str = r#"{"ok":false,"problem":"GET /health answers loopback callers only"}"#;
/// Headers a reverse proxy or tunnel adds: a request carrying one came from elsewhere, even
/// when the proxy itself connects over loopback.
const PROXY_HEADERS: [&str; 5] = [
    "Forwarded",
    "X-Forwarded-For",
    "X-Forwarded-Host",
    "X-Forwarded-Proto",
    "X-Real-IP",
];

pub struct WebhookServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
fn mac_requests(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
) -> std::io::Result<std::sync::mpsc::Receiver<Request>> {
    let listener = Listener::from(listener);
    let http = SslContextWrap::build_ssl_capabilities(None).map_err(std::io::Error::other)?;
    let readers = TaskPool::new(None, None)?;
    // An EOF can make the parser write a response ordered behind the last request.
    // Hand that request directly to dispatch, or drop it here if dispatch has stopped.
    let (send, receive) = std::sync::mpsc::sync_channel(0);
    std::thread::Builder::new().spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok(Some(mut client)) = Server::accept_connection(&listener, &http) else {
                std::thread::sleep(STOP_POLL);
                continue;
            };
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let send = send.clone();
            let read = move || {
                for request in &mut client {
                    let Ok(request) = request else { break };
                    if send.send(request).is_err() {
                        break;
                    }
                }
            };
            if readers.spawn(Box::new(read)).is_err() {
                std::thread::sleep(STOP_POLL);
            }
        }
    })?;
    Ok(receive)
}

impl WebhookServer {
    pub fn start(
        listen: &str,
        webhook: Arc<Webhook>,
        health: Arc<HealthSources>,
    ) -> std::io::Result<Self> {
        Self::start_on(TcpListener::bind(listen)?, webhook, health)
    }

    pub(crate) fn start_on(
        listener: TcpListener,
        webhook: Arc<Webhook>,
        health: Arc<HealthSources>,
    ) -> std::io::Result<Self> {
        Self::listen(listener, move |request| {
            serve(request, &webhook, &health);
        })
    }

    fn listen(
        listener: TcpListener,
        handle: impl Fn(Request) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "macos")]
        let server = mac_requests(listener, Arc::clone(&stop))?;
        #[cfg(not(target_os = "macos"))]
        let server = Server::from_listener(listener, None).map_err(std::io::Error::other)?;
        let handle = Arc::new(handle);
        let flag = Arc::clone(&stop);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                let Ok(request) = server.recv_timeout(STOP_POLL) else {
                    continue;
                };
                #[cfg(not(target_os = "macos"))]
                let Some(request) = request else {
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
                            reason: None,
                        },
                        false,
                    );
                    continue;
                }
                let handle = Arc::clone(&handle);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    handle(request);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            #[cfg(target_os = "macos")]
            {
                // Release any waiting sender and wake the blocking accept.
                drop(server);
                let mut wake = addr;
                if addr.ip().is_unspecified() {
                    wake.set_ip(if addr.is_ipv4() {
                        IpAddr::V4(Ipv4Addr::LOCALHOST)
                    } else {
                        IpAddr::V6(Ipv6Addr::LOCALHOST)
                    });
                }
                let _ = std::net::TcpStream::connect_timeout(&wake, STOP_POLL);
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

fn serve(mut request: Request, webhook: &Webhook, health: &HealthSources) {
    let path = request
        .url()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string();
    if path == HEALTH_PATH {
        let reply = if *request.method() != Method::Get {
            plain(405)
        } else if !is_local(&request) {
            Reply {
                status: 403,
                body: Some(LOCAL_ONLY.into()),
                retry_after_secs: None,
                reason: None,
            }
        } else {
            let report = health.report();
            let body = serde_json::to_string(&report).unwrap_or_else(|_| {
                format!(
                    r#"{{"ok":{},"connected":{},"consecutive_send_failures":{}}}"#,
                    report.ok, report.connected, report.consecutive_send_failures
                )
            });
            Reply {
                status: if report.ok { 200 } else { 503 },
                body: Some(body),
                retry_after_secs: None,
                reason: None,
            }
        };
        respond(request, &reply, true);
        return;
    }
    // Teams delivers by POST. Anything else is someone else knocking (a scanner fetching
    // `/wp-login.php`), so it is refused without being counted as a webhook Teams sent. A `GET`
    // of the webhook may carry the daemon's probe nonce, which only the loopback report shows.
    let delivery = *request.method() == Method::Post;
    if path == MESSAGES_PATH
        && *request.method() == Method::Get
        && let Some(probe) = header(&request, PROBE_HEADER)
    {
        health.probes.record(probe);
    }
    let reply = if path != MESSAGES_PATH {
        Reply::refused(404, "unknown path")
    } else if !delivery {
        plain(405)
    } else if request.body_length().is_some_and(|n| n > MAX_BODY) {
        Reply::refused(413, "payload too large")
    } else {
        let auth = header(&request, "Authorization").map(str::to_owned);
        let mut body = Vec::new();
        let read = request
            .as_reader()
            .take(u64::try_from(MAX_BODY).unwrap_or(u64::MAX) + 1)
            .read_to_end(&mut body);
        match read {
            Ok(_) => webhook.handle(auth.as_deref(), &body),
            Err(_) => Reply::refused(400, "unreadable request body"),
        }
    };
    if reply.status == 200 {
        health.send.record_inbound_ok(now_ms());
    } else if delivery && let Some(reason) = &reply.reason {
        health
            .send
            .record_webhook_rejection(now_ms(), reply.status, &path, reason);
    }
    respond(request, &reply, false);
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    #[cfg(target_os = "macos")]
    let value = request.headers().get(name);
    #[cfg(not(target_os = "macos"))]
    let value = request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| &h.value);
    value.map(|v| v.as_str())
}

/// A loopback peer that names a loopback `Host` (and `Origin`, when it sends one) and came
/// through no proxy: so neither the public endpoint nor a web page's request can read health.
fn is_local(request: &Request) -> bool {
    request
        .remote_addr()
        .is_some_and(|a| is_loopback_ip(a.ip()))
        && !PROXY_HEADERS
            .iter()
            .any(|name| header(request, name).is_some())
        && header(request, "Host").is_none_or(is_loopback_host)
        && header(request, "Origin").is_none_or(origin_is_loopback)
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// `localhost`, `127.x.x.x` or `[::1]`, each with an optional port.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let port_ok = |port: &str| {
        port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok())
    };
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').is_some_and(|(addr, port)| {
            port_ok(port) && addr.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
        });
    }
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        Some(_) => return false,
        None => host,
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

fn origin_is_loopback(origin: &str) -> bool {
    let origin = origin.trim();
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .is_some_and(|authority| {
            !authority.contains(['/', '@', '?', '#']) && is_loopback_host(authority)
        })
}

fn plain(status: u16) -> Reply {
    Reply {
        status,
        body: None,
        retry_after_secs: None,
        reason: None,
    }
}

fn respond(request: Request, reply: &Reply, no_store: bool) {
    let mut response = Response::from_string(reply.body.clone().unwrap_or_default())
        .with_status_code(reply.status);
    if reply.body.is_some()
        && let Ok(h) = Header::from_bytes("Content-Type", "application/json")
    {
        response = response.with_header(h);
    }
    if no_store && let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
        response = response.with_header(h);
    }
    if let Some(secs) = reply.retry_after_secs
        && let Ok(h) = Header::from_bytes("Retry-After", secs.to_string())
    {
        response = response.with_header(h);
    }
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    fn read_ok(client: &mut BufReader<TcpStream>) -> std::io::Result<()> {
        let mut line = String::new();
        client.read_line(&mut line)?;
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        loop {
            line.clear();
            assert_ne!(client.read_line(&mut line)?, 0);
            if line == "\r\n" {
                return Ok(());
            }
        }
    }

    #[test]
    fn stopping_releases_a_request_that_finishes_after_dispatch_stops() -> std::io::Result<()> {
        finish_after_stop(b"Connection: close\r\n")
    }

    #[test]
    fn stopping_releases_a_persistent_request_when_the_client_finishes_writing()
    -> std::io::Result<()> {
        finish_after_stop(b"")
    }

    fn finish_after_stop(connection: &[u8]) -> std::io::Result<()> {
        let server = WebhookServer::listen(TcpListener::bind("127.0.0.1:0")?, |request| {
            respond(request, &plain(200), false);
        })?;
        let mut client = BufReader::new(TcpStream::connect(server.local_addr())?);
        client
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        for _ in 0..2 {
            client
                .get_mut()
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
            read_ok(&mut client)?;
        }
        client
            .get_mut()
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")?;
        client.get_mut().write_all(connection)?;
        server.stop();
        // No dispatcher remains to acknowledge the request when its final line arrives.
        client.get_mut().write_all(b"\r\n")?;
        if connection.is_empty() {
            client.get_ref().shutdown(std::net::Shutdown::Write)?;
        }
        client.read_to_end(&mut Vec::new())?;
        Ok(())
    }

    #[test]
    fn an_early_disconnect_leaves_the_listener_answering() -> std::io::Result<()> {
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "server::tests::disconnect_fixture"])
            .arg("--nocapture")
            .output()?;
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && out.contains("next request answered"),
            "{}: {out}\n{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
        Ok(())
    }

    #[test]
    #[ignore = "runs in its own process with the sense's fatal panic hook"]
    fn disconnect_fixture() -> Result<(), Box<dyn std::error::Error>> {
        ouro_sense_sdk::version_asked("sense-teams", env!("OURO_BUILD_COMMIT"));
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        // Queue one complete request, then disconnect before accept can look up the peer.
        let mut client = TcpStream::connect(addr)?;
        socket2::SockRef::from(&client).set_linger(Some(Duration::ZERO))?;
        client.write_all(b"GET /gone HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
        drop(client);

        let server = WebhookServer::listen(listener, |request| {
            assert_eq!(request.url(), "/health");
            assert!(is_local(&request));
            respond(request, &plain(200), true);
        })?;
        let response = ureq::get(&format!("http://{addr}/health"))
            .timeout(Duration::from_secs(10))
            .call()?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.header("Cache-Control"), Some("no-store"));
        server.stop();
        println!("next request answered");
        Ok(())
    }

    #[test]
    fn loopback_hosts_and_origins_are_recognised() {
        for host in [
            "localhost",
            "LOCALHOST:3978",
            "127.0.0.1",
            "127.9.9.9:80",
            "[::1]",
            "[::1]:3978",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "bot.example.test",
            "bot.example.test:443",
            "10.0.0.1",
            "localhost:x",
            "[::2]:80",
            "[::1",
            "localhost.evil.test",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        assert!(origin_is_loopback("http://localhost:3978"));
        assert!(origin_is_loopback("https://127.0.0.1"));
        for origin in [
            "null",
            "https://bot.example.test",
            "http://localhost/x",
            "http://user@localhost",
            "file://",
        ] {
            assert!(!origin_is_loopback(origin), "{origin}");
        }
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("::ffff:10.0.0.1".parse().unwrap()));
    }
}
