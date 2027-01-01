//! Authenticated Telegram webhook server + long-polling `getUpdates` loop.

use crate::api::TelegramApi;
use crate::files::Files;
use crate::outbound::{TelegramHandler, lock};
use crate::update::{ParsedUpdate, parse_update};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ClientError, InboundAck, InboundParams, OffsetFile, SenseClient, code, now_ms,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tiny_http::{Header, Method, Response, Server, StatusCode};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

pub trait InboundSink: Send + Sync {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError>;

    /// Whether the agent is there to take a message, waiting up to `limit` for it.
    fn ready(&self, _limit: Duration) -> bool {
        true
    }
}

impl InboundSink for SenseClient {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        SenseClient::send_inbound(self, params)
    }

    fn ready(&self, limit: Duration) -> bool {
        self.wait_connected(limit)
    }
}

struct DedupeRing {
    cap: usize,
    order: VecDeque<u64>,
    set: HashSet<u64>,
}

impl DedupeRing {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn contains(&self, id: u64) -> bool {
        self.set.contains(&id)
    }

    fn insert(&mut self, id: u64) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct Webhook {
    secret: String,
    api: Arc<TelegramApi>,
    handler: Arc<TelegramHandler>,
    files: Files,
    sink: Arc<dyn InboundSink>,
    telemetry: Arc<dyn TelemetrySink>,
    seen: std::sync::Mutex<DedupeRing>,
}

impl Webhook {
    pub fn new(
        secret: String,
        api: Arc<TelegramApi>,
        handler: Arc<TelegramHandler>,
        files: Files,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            secret,
            api,
            handler,
            files,
            sink,
            telemetry,
            seen: std::sync::Mutex::new(DedupeRing::new(4096)),
        }
    }

    pub fn verify_secret(&self, header_val: Option<&str>) -> bool {
        let Some(got) = header_val else {
            return false;
        };
        if self.secret.is_empty() {
            return false;
        }
        let a = Sha256::digest(self.secret.as_bytes());
        let b = Sha256::digest(got.as_bytes());
        bool::from(a.ct_eq(&b))
    }

    pub fn handle(
        &self,
        secret_header: Option<&str>,
        raw_body: &[u8],
    ) -> (u16, Option<u64>, &'static str) {
        if !self.verify_secret(secret_header) {
            return (401, None, "unauthorized");
        }
        let Ok(val) = serde_json::from_slice::<Value>(raw_body) else {
            return (400, None, "invalid json");
        };
        let parsed = match parse_update(&val, now_ms()) {
            Ok(p) => p,
            Err(_) => return (400, None, "bad update"),
        };
        let ParsedUpdate::Inbound {
            update_id,
            mut params,
            callback_query_id,
            file,
        } = parsed
        else {
            return (200, None, "ignored");
        };
        if lock(&self.seen).contains(update_id) {
            return (200, None, "duplicate");
        }
        resolve_tokenized_callback(&self.handler, &mut params);
        if file.is_some_and(|file| !self.files.attach(update_id, &file, &mut params)) {
            return (503, None, "stopping");
        }
        match self.sink.send_inbound(&params) {
            Ok(_) => {
                lock(&self.seen).insert(update_id);
                if let Some(cq_id) = callback_query_id.as_deref() {
                    self.api.answer_callback_query(cq_id, Some("Received"));
                }
                (200, None, "ok")
            }
            Err(ClientError::Backpressure) => (429, Some(2), "host busy"),
            Err(e) => {
                self.telemetry.emit(
                    TelemetryEvent::new("sense_telegram", "inbound_failed", Level::Warn, now_ms())
                        .attr("error", e.to_string()),
                );
                (503, None, "host unavailable")
            }
        }
    }
}

fn resolve_tokenized_callback(handler: &TelegramHandler, params: &mut InboundParams) {
    for block in &mut params.content_blocks {
        if let ouro_sense_sdk::ContentBlock::Text { text } = block
            && let Some((decision, request_id, digest)) = handler.resolve_callback(text)
        {
            *block = ouro_sense_sdk::ContentBlock::ApprovalAnswer {
                request_id,
                digest,
                decision,
            };
        }
    }
}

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
    let path = req.url().split('?').next().unwrap_or("").to_string();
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
        .find(|h| h.field.equiv("X-Telegram-Bot-Api-Secret-Token"))
        .map(|h| h.value.as_str().to_string());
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
    let (status, retry_after, body) = webhook.handle(secret.as_deref(), &buf);
    let mut resp = Response::from_string(body).with_status_code(StatusCode(status));
    if let Some(sec) = retry_after
        && let Ok(h) = Header::from_bytes("Retry-After", sec.to_string())
    {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

/// The first update Telegram has not been told the host has.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offset {
    pub next_update_id: u64,
}

/// Long-polling worker: advances offset atomically only after host acknowledges each update.
/// `health` hears what each answer from Telegram means for messages getting in: the problem, or
/// `None` when they do.
#[allow(clippy::too_many_arguments)]
pub fn run_poll_loop(
    stop: &AtomicBool,
    store: &OffsetFile<Offset>,
    api: &TelegramApi,
    handler: &TelegramHandler,
    files: &Files,
    sink: &Arc<dyn InboundSink>,
    telemetry: &Arc<dyn TelemetrySink>,
    timeout_secs: u64,
    health: &dyn Fn(Option<String>),
) {
    let mut offset = match store.load() {
        Ok(o) => o.map_or(0, |o| o.next_update_id),
        Err(e) => {
            telemetry.emit(
                TelemetryEvent::new(
                    "sense_telegram",
                    "offset_load_failed",
                    Level::Error,
                    now_ms(),
                )
                .attr("error", e.to_string()),
            );
            health(Some(format!(
                "It can't read how far it got in Telegram's messages, so it takes none: {e}"
            )));
            return;
        }
    };
    while !stop.load(Ordering::SeqCst) {
        // Telegram gives a bot's messages to one program, so one whose agent stopped leaves them
        // to the agent's next computer. 1 s: Claude 12-28, soon enough to notice `stop`; a guess.
        if !sink.ready(Duration::from_secs(1)) {
            continue;
        }
        match api.get_updates(offset, timeout_secs) {
            Ok(updates) => {
                health(None);
                for u in updates {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(parsed) = parse_update(&u, now_ms()) else {
                        continue;
                    };
                    match parsed {
                        ParsedUpdate::Ignored { update_id, .. } => {
                            offset = offset.max(update_id.saturating_add(1));
                            let _ = store.save(&Offset {
                                next_update_id: offset,
                            });
                        }
                        ParsedUpdate::Inbound {
                            update_id,
                            mut params,
                            callback_query_id,
                            file,
                        } => {
                            resolve_tokenized_callback(handler, &mut params);
                            if file.is_some_and(|f| !files.attach(update_id, &f, &mut params)) {
                                return;
                            }
                            if sink.send_inbound(&params).is_ok() {
                                if let Some(cq) = callback_query_id.as_deref() {
                                    api.answer_callback_query(cq, Some("Received"));
                                }
                                offset = offset.max(update_id.saturating_add(1));
                                let _ = store.save(&Offset {
                                    next_update_id: offset,
                                });
                            } else {
                                std::thread::sleep(Duration::from_millis(250));
                                break;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                // A lost connection comes back by itself; a refused token or a second program
                // on the same bot doesn't.
                if e.code == code::TERMINAL {
                    health(Some(format!(
                        "Telegram refuses to hand over this bot's messages: {}",
                        e.message
                    )));
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}
