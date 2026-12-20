//! Health of `sense-mail`, and the loopback `GET /health` that reports it when the sense runs
//! with `--health-listen`.
//!
//! Answers "why is the agent not seeing or sending mail?" on one local URL: whether the sense
//! is linked to the daemon, whether its sends are failing in a row, when it last read the
//! mailbox and how many reads failed, and when mail last reached the agent. The report holds
//! counts and times only: never an address, a subject, a token or an error's text.
//!
//! The listener binds loopback addresses only, and answers a caller on this machine only: a
//! request through a proxy or from a web page gets `403`.

use ouro_sense_sdk::{HealthPublisher, SenseClient};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// Failed sends, or failed mailbox reads, in a row before `GET /health` answers `503`: one
/// blip stays `200`, a run of failures does not.
pub const UNHEALTHY_CONSECUTIVE_FAILURES: u32 = 2;

const HEALTH_PATH: &str = "/health";
const LOCAL_ONLY: &str = r#"{"ok":false,"problem":"GET /health answers loopback callers only"}"#;
const NOT_FOUND: &str = r#"{"ok":false,"problem":"sense-mail serves GET /health only"}"#;
/// Headers a reverse proxy or tunnel adds: a request carrying one came from elsewhere, even
/// when the proxy itself connects over loopback.
const PROXY_HEADERS: [&str; 7] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
    "true-client-ip",
];
/// The most a request head may hold; a longer one is refused unread.
const MAX_HEAD_BYTES: u64 = 8 * 1024;
/// How long one caller may take to send its request or read the answer.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// Callers answered at once; one more is closed unanswered, so a stuck caller cannot pile up
/// threads.
const MAX_CONNECTIONS: usize = 16;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `GET /health` body. `ok` holds only when the sense is linked to the daemon, its sends
/// are not failing in a row, and its mailbox reads are not failing in a row: any one of those
/// leaves mail unread or unanswered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailHealthReport {
    pub ok: bool,
    /// The Sense Protocol link to the daemon is up.
    pub connected: bool,
    pub consecutive_send_failures: u32,
    pub last_success_ms: Option<u64>,
    pub last_failure_ms: Option<u64>,
    /// When the mailbox was last read without an error.
    pub last_poll_ms: Option<u64>,
    /// When mail, or a Screener notice, was last handed to the daemon.
    pub last_inbound_ms: Option<u64>,
    /// Mailbox reads that failed since the sense started.
    pub poll_errors: u64,
    /// Mailbox reads that failed since the last one that worked.
    pub consecutive_poll_failures: u32,
}

#[derive(Debug, Default)]
struct State {
    consecutive_send_failures: u32,
    last_success_ms: Option<u64>,
    last_failure_ms: Option<u64>,
    last_poll_ms: Option<u64>,
    last_inbound_ms: Option<u64>,
    poll_errors: u64,
    consecutive_poll_failures: u32,
}

/// Thread-safe counters behind `GET /health`.
#[derive(Debug, Default)]
pub struct MailHealth {
    state: Mutex<State>,
    publisher: HealthPublisher,
}

impl MailHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// The mail adapter took an outbound message.
    pub fn record_send_ok(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.consecutive_send_failures = 0;
        s.last_success_ms = Some(now_ms);
        drop(s);
        self.publish();
    }

    /// The mail adapter failed to send: the work substrate refused it or did not answer.
    pub fn record_send_failure(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
        s.last_failure_ms = Some(now_ms);
        drop(s);
        self.publish();
    }

    /// The mailbox was read.
    pub fn record_poll_ok(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.consecutive_poll_failures = 0;
        s.last_poll_ms = Some(now_ms);
        drop(s);
        self.publish();
    }

    /// Reading the mailbox failed.
    pub fn record_poll_failure(&self) {
        let mut s = lock(&self.state);
        s.poll_errors = s.poll_errors.saturating_add(1);
        s.consecutive_poll_failures = s.consecutive_poll_failures.saturating_add(1);
        drop(s);
        self.publish();
    }

    /// From now on, tells the daemon over `client` when sends or mailbox reads fail in a row,
    /// and when they work again ([`MailHealth::problem`]).
    pub fn publish_to(&self, client: &Arc<SenseClient>) {
        self.publisher.attach(client);
    }

    fn publish(&self) {
        self.publisher.publish(|| self.problem());
    }

    /// What the daemon is told while sends or mailbox reads fail in a row. `None` while both
    /// work.
    pub fn problem(&self) -> Option<String> {
        let s = lock(&self.state);
        if s.consecutive_poll_failures >= UNHEALTHY_CONSECUTIVE_FAILURES {
            return Some(format!(
                "{} mailbox reads failed in a row, so new mail isn't reaching the agent",
                s.consecutive_poll_failures
            ));
        }
        (s.consecutive_send_failures >= UNHEALTHY_CONSECUTIVE_FAILURES).then(|| {
            format!(
                "{} mail sends failed in a row, so people aren't getting replies",
                s.consecutive_send_failures
            )
        })
    }

    /// Mail, or a Screener notice, was handed to the daemon.
    pub fn record_inbound(&self, now_ms: u64) {
        lock(&self.state).last_inbound_ms = Some(now_ms);
    }

    /// The report `GET /health` serves, given whether the link to the daemon is up now.
    pub fn report(&self, connected: bool) -> MailHealthReport {
        let s = lock(&self.state);
        MailHealthReport {
            ok: connected
                && s.consecutive_send_failures < UNHEALTHY_CONSECUTIVE_FAILURES
                && s.consecutive_poll_failures < UNHEALTHY_CONSECUTIVE_FAILURES,
            connected,
            consecutive_send_failures: s.consecutive_send_failures,
            last_success_ms: s.last_success_ms,
            last_failure_ms: s.last_failure_ms,
            last_poll_ms: s.last_poll_ms,
            last_inbound_ms: s.last_inbound_ms,
            poll_errors: s.poll_errors,
            consecutive_poll_failures: s.consecutive_poll_failures,
        }
    }
}

/// Produces the report for each `GET /health`.
pub type ReportSource = Box<dyn Fn() -> MailHealthReport + Send + Sync>;

/// The loopback listener serving `GET /health`.
pub struct HealthServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HealthServer {
    /// Binds `listen` (such as `127.0.0.1:18795` or `localhost:18795`) and serves `/health`
    /// from `report`. Refuses an address that is not loopback, since the report is for this
    /// machine only.
    pub fn start(listen: &str, report: ReportSource) -> io::Result<Self> {
        let addrs = loopback_addrs(listen)?;
        let listener = TcpListener::bind(&addrs[..])?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let report = Arc::new(report);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                let Ok((stream, peer)) = listener.accept() else {
                    std::thread::sleep(ACCEPT_POLL);
                    continue;
                };
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let report = Arc::clone(&report);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    serve(stream, peer, &report);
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

impl Drop for HealthServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The addresses `listen` names, all of them loopback, or an error that says what to pass.
/// [`HealthServer::start`] checks this too; call it first to refuse a bad `--health-listen`
/// before anything else starts.
pub fn loopback_addrs(listen: &str) -> io::Result<Vec<SocketAddr>> {
    let refuse = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--health-listen `{listen}` {why}; give a loopback address and port, such as 127.0.0.1:18795"
            ),
        )
    };
    let addrs: Vec<SocketAddr> = listen
        .trim()
        .to_socket_addrs()
        .map_err(|_| refuse("is not an address and port"))?
        .collect();
    if addrs.is_empty() {
        return Err(refuse("names no address"));
    }
    if !addrs.iter().all(|a| is_loopback_ip(a.ip())) {
        return Err(refuse(
            "is not loopback, and /health is for this machine only",
        ));
    }
    Ok(addrs)
}

/// One request: read its head, answer, close.
fn serve(stream: TcpStream, peer: SocketAddr, report: &ReportSource) {
    // An accepted socket can inherit the listener's non-blocking mode.
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        return;
    }
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let (status, body) = match read_head(reader) {
        Some(head) => answer(&head, peer, report),
        None => (400, r#"{"ok":false,"problem":"bad request"}"#.to_string()),
    };
    let mut stream = stream;
    let _ = write_response(&mut stream, status, &body);
}

/// A request's method, path (query and fragment dropped) and headers (names lowercased).
struct Head {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn read_head(stream: TcpStream) -> Option<Head> {
    let mut reader = BufReader::new(stream.take(MAX_HEAD_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    parts.next().filter(|v| v.starts_with("HTTP/"))?;
    let path = target
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string();
    let mut headers = Vec::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let field = line.trim_end_matches(['\r', '\n']);
        if field.is_empty() {
            break;
        }
        let (name, value) = field.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Some(Head {
        method,
        path,
        headers,
    })
}

fn answer(head: &Head, peer: SocketAddr, report: &ReportSource) -> (u16, String) {
    if head.path != HEALTH_PATH {
        return (404, NOT_FOUND.into());
    }
    if head.method != "GET" {
        return (405, r#"{"ok":false,"problem":"use GET"}"#.into());
    }
    if !is_local(head, peer) {
        return (403, LOCAL_ONLY.into());
    }
    let report = report();
    // The fallback keeps every count `ouro-v2 doctor` reads, should the report not serialize.
    let body = serde_json::to_string(&report).unwrap_or_else(|_| {
        format!(
            r#"{{"ok":{},"connected":{},"consecutive_send_failures":{},"poll_errors":{},"consecutive_poll_failures":{}}}"#,
            report.ok,
            report.connected,
            report.consecutive_send_failures,
            report.poll_errors,
            report.consecutive_poll_failures
        )
    });
    (if report.ok { 200 } else { 503 }, body)
}

fn write_response(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Service Unavailable",
    };
    let allow = if status == 405 { "Allow: GET\r\n" } else { "" };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n{allow}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

/// A loopback peer that names a loopback `Host` (and `Origin`, when it sends one) and came
/// through no proxy: so neither another machine nor a web page's request can read health.
fn is_local(head: &Head, peer: SocketAddr) -> bool {
    is_loopback_ip(peer.ip())
        && !PROXY_HEADERS.iter().any(|name| head.header(name).is_some())
        && head.header("host").is_none_or(is_loopback_host)
        && head.header("origin").is_none_or(origin_is_loopback)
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn failing_sends_or_reads_in_a_row_or_a_dropped_link_turn_the_report_not_ok() {
        let health = MailHealth::new();
        let fresh = health.report(true);
        assert!(fresh.ok);
        assert_eq!(fresh.last_poll_ms, None);
        assert!(!health.report(false).ok, "no link to the daemon is not ok");

        health.record_send_failure(10);
        assert!(health.report(true).ok, "one failed send is a blip");
        health.record_send_failure(20);
        let failing = health.report(true);
        assert!(!failing.ok);
        assert_eq!(failing.consecutive_send_failures, 2);
        assert_eq!(failing.last_failure_ms, Some(20));
        health.record_send_ok(30);
        let sent = health.report(true);
        assert!(sent.ok);
        assert_eq!(sent.consecutive_send_failures, 0);
        assert_eq!(sent.last_success_ms, Some(30));

        health.record_poll_failure();
        assert!(health.report(true).ok, "one failed read is a blip");
        health.record_poll_failure();
        let deaf = health.report(true);
        assert!(!deaf.ok);
        assert_eq!(deaf.consecutive_poll_failures, 2);
        assert_eq!(deaf.poll_errors, 2);
        health.record_poll_ok(40);
        health.record_inbound(41);
        let reading = health.report(true);
        assert!(reading.ok);
        assert_eq!(reading.consecutive_poll_failures, 0);
        assert_eq!(reading.poll_errors, 2, "the total stays");
        assert_eq!(reading.last_poll_ms, Some(40));
        assert_eq!(reading.last_inbound_ms, Some(41));
    }

    #[test]
    fn only_loopback_addresses_are_served() {
        assert!(loopback_addrs("127.0.0.1:0").is_ok());
        assert!(loopback_addrs("[::1]:0").is_ok());
        for listen in ["0.0.0.0:18795", "192.168.1.5:18795", "[::]:18795"] {
            let err = loopback_addrs(listen).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(err.to_string().contains("is not loopback"), "{err}");
        }
        let err = loopback_addrs("no-port").unwrap_err();
        assert!(
            err.to_string().contains("is not an address and port"),
            "{err}"
        );
        assert!(err.to_string().contains("127.0.0.1:18795"), "{err}");
    }

    #[test]
    fn loopback_hosts_and_origins_are_recognised() {
        for host in [
            "localhost",
            "LOCALHOST:18795",
            "127.0.0.1",
            "127.9.9.9:80",
            "[::1]",
            "[::1]:18795",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "mail.example.test",
            "10.0.0.1",
            "localhost:x",
            "[::2]:80",
            "[::1",
            "localhost.evil.test",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        assert!(origin_is_loopback("http://localhost:18795"));
        for origin in [
            "null",
            "https://mail.example.test",
            "http://localhost/x",
            "http://user@localhost",
        ] {
            assert!(!origin_is_loopback(origin), "{origin}");
        }
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("::ffff:10.0.0.1".parse().unwrap()));
    }
}
