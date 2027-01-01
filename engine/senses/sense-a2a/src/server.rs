//! Hardened HTTP-edge A2A JSON-RPC server:
//! - Serves `GET /.well-known/agent-card.json` & `/agent-card.json` carrying our `did:key`.
//! - Enforces the shared 1 MiB request body cap (HTTP 413) before parsing.
//! - Enforces per-IP token-bucket rate limiting (HTTP 429).
//! - Rejects unsigned/plain-text `message/send` at the HTTP edge (HTTP 401 — zero
//!   unauthenticated fallthrough!).
//! - Unseals X25519 envelope, verifies Ed25519 signature + signed `binding` + freshness +
//!   durable `SeenLedger` replay check BEFORE forwarding `sense.inbound` to host!
//! - Serves `GET /health` to callers on this machine only: the listener usually faces the
//!   internet, so a request from another host, through a proxy or tunnel, or from a web page
//!   gets `403`. Every delivery (a `POST`) it turns away is counted with its path scrubbed and
//!   the sense's own reason code, so the report says why peers are not getting through.

use crate::crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, FriendsKind, SealedEnvelope,
    check_envelope_binding, decode_did_key, message_envelope, message_send_request,
    open_sealed_envelope, seal_envelope, verify_envelope_signature, x25519_public_from_ed25519,
};
use crate::handoff::KEY_HANDOFFS_FIELD;
use crate::program::DaemonProgram;
use crate::seen::SeenLedger;
use crate::sense::A2AHandler;
use crate::{MAX_A2A_REQUEST_BYTES, TRANSPORT, attachments};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ClientError, ContentBlock, Decision, InboundParams, SenseClient, code, now_ms,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server, StatusCode};

const HEALTH_PATH: &str = "/health";
const LOCAL_ONLY: &str = r#"{"ok":false,"problem":"GET /health answers loopback callers only"}"#;
/// Headers a reverse proxy or tunnel adds: a request carrying one came from elsewhere, even
/// when the proxy itself connects over loopback.
const PROXY_HEADERS: [&str; 7] = [
    "Forwarded",
    "X-Forwarded-For",
    "X-Forwarded-Host",
    "X-Forwarded-Proto",
    "X-Real-IP",
    "CF-Connecting-IP",
    "True-Client-IP",
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub max_requests: u32,
    pub window_ms: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_requests: ouro_sense_sdk::A2A_REQUESTS,
            window_ms: ouro_sense_sdk::A2A_WINDOW_MS,
        }
    }
}

struct IpWindow {
    window_start_ms: u64,
    count: u32,
}

struct RateLimiter {
    cfg: RateLimitConfig,
    buckets: HashMap<String, IpWindow>,
}

impl RateLimiter {
    fn new(cfg: RateLimitConfig) -> Self {
        Self {
            cfg,
            buckets: HashMap::new(),
        }
    }

    fn allow(&mut self, key: &str, now: u64) -> bool {
        if self.buckets.len() > 4096 {
            self.buckets
                .retain(|_, w| now.saturating_sub(w.window_start_ms) < self.cfg.window_ms);
        }
        let entry = self.buckets.entry(key.into()).or_insert(IpWindow {
            window_start_ms: now,
            count: 0,
        });
        if now.saturating_sub(entry.window_start_ms) >= self.cfg.window_ms {
            entry.window_start_ms = now;
            entry.count = 0;
        }
        if entry.count >= self.cfg.max_requests {
            return false;
        }
        entry.count += 1;
        true
    }
}

/// Checks a sealed message and hands it to the daemon, whichever way it came.
pub struct Intake {
    pub identity: A2AIdentity,
    pub seen: Arc<dyn SeenLedger>,
    pub client: Arc<SenseClient>,
    pub telemetry: Arc<dyn TelemetrySink>,
    /// Knows the peers file and keeps the counters `GET /health` reports.
    pub handler: Arc<A2AHandler>,
    pub staging_dir: Option<std::path::PathBuf>,
}

impl Intake {
    /// Hands `sealed` to the daemon and returns its id and file count, or the status and
    /// reason it was refused with. `origin` is the route it came by, `direct` or `relay`.
    pub fn take(
        &self,
        sealed: &SealedEnvelope,
        origin: &'static str,
    ) -> Result<(String, usize), (u16, &'static str)> {
        let now = now_ms();
        let (mut inbound, seen_key, files) = verify_message(
            sealed,
            &self.identity,
            self.seen.as_ref(),
            &BindingOptions::default(),
            now,
            origin,
        )
        .inspect_err(|(_, reason)| {
            self.telemetry.emit(
                TelemetryEvent::new("sense_a2a", "envelope_rejected", Level::Warn, now)
                    .attr("reason", *reason)
                    .attr("origin", origin),
            );
        })?;

        // A peer that changed its key is moved to it first, so this message is judged as that peer's.
        if let Some(meta) = inbound.transport_meta.as_object_mut()
            && let Some(carried) = meta.remove(KEY_HANDOFFS_FIELD)
            && !self
                .handler
                .follow_key_change(&inbound.sender_external_id, &carried)
        {
            return Err((503, KEY_CHANGE_UNSAVED));
        }
        if inbound.content_blocks.is_empty() && files.is_none() {
            // Heard, whoever it is. The daemon has nothing to answer.
            return Ok((inbound.idempotency_key, 0));
        }
        // Its answer was lost and the sender changed its key before it tried again.
        let signer = &inbound.sender_external_id;
        let before = self.handler.past_dids(signer);
        if (before.iter()).any(|old| self.seen.is_seen(&seen_key.replacen(signer, old, 1))) {
            return Err((409, REPLAYED));
        }

        // Only a peer in the peers file may be trusted above Friend.
        if self.handler.knows(&inbound.sender_external_id) {
            inbound.transport_meta["peer"] = json!(true);
            if let Some(parts) = files {
                let dir = self
                    .staging_dir
                    .as_deref()
                    .ok_or((400, "attachments_unsupported"))?;
                inbound.attachments = attachments::receive(dir, parts)?;
            }
        } else if files.is_some() {
            return Err((403, "attachments_require_a_listed_peer"));
        } else {
            inbound.transport_meta["board"] = Value::Null;
        }
        match self.client.send_inbound(&inbound) {
            // Not marked seen, so the same message sent again hears this and not "replayed".
            Ok(ack) if !ack.accepted => Err((403, UNKNOWN_SENDER)),
            Ok(_) => {
                // Mark seen ONLY after cryptographic verification & host intake acceptance.
                self.seen.mark_seen(&seen_key, now);
                self.handler
                    .record_inbound(&inbound.sender_external_id, origin);
                Ok((inbound.idempotency_key, inbound.attachments.len()))
            }
            Err(ClientError::Backpressure) => Err((429, "host_backpressure")),
            Err(ClientError::Rejected(e)) if e.code != code::INTERNAL_ERROR => {
                Err((503, "host_unavailable"))
            }
            Err(ClientError::NotConnected) => Err((503, "host_unavailable")),
            // The daemon may have it, so this isn't a refusal. Sent again, it is heard once.
            Err(_) => Err((503, HOST_UNCONFIRMED)),
        }
    }
}

pub struct ServerContext {
    pub agent_name: String,
    pub public_url: Option<String>,
    pub intake: Arc<Intake>,
    daemon_program: Arc<DaemonProgram>,
    agent_file: Option<PathBuf>,
    limiter: Mutex<RateLimiter>,
}

pub struct A2AHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub struct ServerStartParams {
    pub listen: String,
    pub agent_name: String,
    pub public_url: Option<String>,
    pub rate_limit: RateLimitConfig,
    pub intake: Arc<Intake>,
    pub daemon_program: Arc<DaemonProgram>,
    pub agent_file: Option<PathBuf>,
}

/// Whether this agent's model is billed by use, as its own `agent.json` says now. Only these words
/// reach the card, whatever the file holds.
fn model_billing(agent_file: Option<&Path>) -> &'static str {
    let agent = agent_file
        .and_then(|file| std::fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    match agent["senses"]["a2a"]["modelBilling"].as_str() {
        Some("by-use") => "by-use",
        Some("plan") => "plan",
        _ => "unknown",
    }
}

impl A2AHttpServer {
    pub fn start(params: ServerStartParams) -> std::io::Result<Self> {
        let server = Server::http(&params.listen)
            .map_err(|e| std::io::Error::other(format!("bind {}: {e}", params.listen)))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| std::io::Error::other("listener has no IP address"))?;
        let ctx = Arc::new(ServerContext {
            agent_name: params.agent_name,
            public_url: params.public_url,
            intake: params.intake,
            daemon_program: params.daemon_program,
            agent_file: params.agent_file,
            limiter: Mutex::new(RateLimiter::new(params.rate_limit)),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(100)) {
                    Ok(Some(req)) => serve_one(req, &ctx),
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

/// Friends' limit on a conversation id, in UTF-16 code units as JavaScript counts them.
pub const MAX_CONVERSATION_ID_CHARS: usize = 256;

/// A conversation id friends accepts: not blank, and at most 256 UTF-16 code units.
pub fn valid_conversation_id(id: &str) -> bool {
    !id.trim().is_empty() && id.encode_utf16().count() <= MAX_CONVERSATION_ID_CHARS
}

/// Verifies a text-only envelope. Use [`Intake::take`] for messages with files.
/// The conversation is the
/// signer, so a reply reaches it through the peer directory; the envelope's conversation id
/// becomes the thread.
pub fn verify_and_build_inbound(
    sealed: &SealedEnvelope,
    identity: &A2AIdentity,
    seen: &dyn SeenLedger,
    opts: &BindingOptions,
    now: u64,
    origin: &str,
) -> Result<(InboundParams, String), (u16, &'static str)> {
    let (inbound, key, files) = verify_message(sealed, identity, seen, opts, now, origin)?;
    if files.is_some() {
        return Err((400, "attachments_require_intake"));
    }
    Ok((inbound, key))
}

// Keep file data out of InboundParams. Only Intake can check the signer's peer entry
// after a key change and stage the files under this agent's own state directory.
fn verify_message(
    sealed: &SealedEnvelope,
    identity: &A2AIdentity,
    seen: &dyn SeenLedger,
    opts: &BindingOptions,
    now: u64,
    origin: &str,
) -> Result<(InboundParams, String, Option<Value>), (u16, &'static str)> {
    let mut opened = open_sealed_envelope(sealed, identity).map_err(|_| (401, UNSEAL_FAILED))?;
    let Some(sender_ed25519_pub) = decode_did_key(&opened.signer_did) else {
        return Err((401, "invalid_signer_did"));
    };
    if !verify_envelope_signature(&opened.envelope, &sender_ed25519_pub) {
        return Err((401, "invalid_signature"));
    }
    let (binding_id, seen_key) =
        match check_envelope_binding(&opened, &identity.did, seen, now, opts) {
            BindingOutcome::Accepted {
                binding_id,
                seen_key,
            } => (binding_id, seen_key),
            BindingOutcome::Rejected(crate::crypto::BindingRejection::Replayed) => {
                return Err((409, REPLAYED));
            }
            BindingOutcome::Rejected(crate::crypto::BindingRejection::FromTheFuture) => {
                return Err((401, FROM_THE_FUTURE));
            }
            BindingOutcome::Rejected(_) => return Err((401, "binding_or_freshness_rejected")),
        };

    // Replies go to the peer, so the peer is the conversation. Its signed conversation id
    // (friends' A2A `contextId`) names the thread, and the reply carries it back.
    let thread_id = opened
        .envelope
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|id| valid_conversation_id(id))
        .filter(|id| *id != opened.signer_did && *id != identity.did)
        .map(str::to_string);

    let files = opened.envelope.get_mut("attachments").map(Value::take);
    let content_blocks = if let Some(ans) = opened
        .envelope
        .get("approvalAnswer")
        .and_then(Value::as_object)
    {
        if files.is_some() {
            return Err((400, "approval_cannot_have_attachments"));
        }
        let req_id = ans
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or(&binding_id)
            .to_string();
        let digest = ans
            .get("digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let dec = match ans.get("decision").and_then(Value::as_str) {
            Some("granted") | Some("approve") => Decision::Granted,
            _ => Decision::Denied,
        };
        vec![ContentBlock::ApprovalAnswer {
            request_id: req_id,
            digest,
            decision: dec,
        }]
    } else {
        let text = opened
            .envelope
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        // With no text, a changed key's handoffs are all it says: [`Intake::take`] ends it there.
        let tells = opened.envelope.get(KEY_HANDOFFS_FIELD).is_some();
        match text.is_empty() {
            true if tells || files.is_some() => vec![],
            true => return Err((400, "empty_message")),
            false => vec![ContentBlock::Text { text }],
        }
    };

    let params = InboundParams {
        idempotency_key: format!("a2a:{seen_key}"),
        transport: TRANSPORT.into(),
        conversation_id: opened.signer_did.clone(),
        thread_id,
        sender_external_id: opened.signer_did.clone(),
        sent_at: now,
        content_blocks,
        attachments: vec![],
        transport_meta: json!({
            "origin": origin,
            "signer_did": opened.signer_did,
            "binding_id": binding_id,
            "friends_kind": opened.friends_kind.as_str(),
            "on_behalf_of": opened.envelope.get("onBehalfOf"),
            "board": opened.envelope.get("board"),
            KEY_HANDOFFS_FIELD: opened.envelope.get(KEY_HANDOFFS_FIELD),
        }),
    };
    Ok((params, seen_key, files))
}

/// The refusal of a message issued later than now: one of the two clocks is wrong, and it can be
/// taken once they agree.
pub(crate) const FROM_THE_FUTURE: &str = "issued_in_the_future";

/// Why a message was refused whose sender's key change couldn't be written down. It can be sent
/// again, and the relay keeps it.
pub(crate) const KEY_CHANGE_UNSAVED: &str = "key_change_unsaved";

/// What a peer that already has a message answers when it arrives again.
pub(crate) const REPLAYED: &str = "replayed_envelope";
/// The daemon was asked to take a message and gave no clear answer.
pub(crate) const HOST_UNCONFIRMED: &str = "host_unconfirmed";
const UNSEAL_FAILED: &str = "unseal_failed";
const UNKNOWN_SENDER: &str = "unknown_sender";

fn serve_one(mut req: tiny_http::Request, ctx: &ServerContext) {
    let path = req.url().split(['?', '#']).next().unwrap_or("").to_string();
    let method = req.method().clone();
    if method == Method::Get && path == HEALTH_PATH && is_local(&req) {
        // Ahead of the rate limit: behind a tunnel every peer arrives from 127.0.0.1, and
        // their requests must not use up the doctor's answer.
        respond_health(req, ctx);
        return;
    }
    let remote = req
        .remote_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    // Peers deliver by POST; a refused one is counted for `/health`. Anything else is someone
    // else knocking, such as a scanner, and is refused without being counted.
    let refuse = |req: tiny_http::Request, status: u16, reason: &'static str, body: &Value| {
        if method == Method::Post {
            ctx.intake
                .handler
                .health()
                .record_rejection(now_ms(), status, &path, reason);
        }
        respond_json(req, status, body);
    };
    if !lock(&ctx.limiter).allow(&remote, now_ms()) {
        refuse(req, 429, "rate_limited", &json!({"error": "rate_limited"}));
        return;
    }

    if method == Method::Get {
        if path == HEALTH_PATH {
            respond(req, 403, LOCAL_ONLY.into(), true);
            return;
        }
        if path == "/.well-known/agent-card.json" || path == "/agent-card.json" {
            let daemon_answers = ctx.intake.client.wait_connected(Duration::ZERO);
            let mut card = json!({
                "name": ctx.agent_name,
                "description": "Ouroboros v2 signed A2A agent",
                "version": "2.0.0",
                "did": ctx.intake.identity.did,
                "url": ctx.public_url,
                "supportedInterfaces": ctx.public_url.iter().map(|url| json!({
                    "url": url,
                    "protocolBinding": "JSONRPC",
                    "protocolVersion": "1.0"
                })).collect::<Vec<_>>(),
                "capabilities": {"streaming": false, "pushNotifications": false},
                "defaultInputModes": ["application/json"],
                "defaultOutputModes": ["application/json"],
                "skills": [],
                // Which machine this agent runs on, whatever address a peer reaches it at.
                "metadata": {"ouro": {
                    "machineId": ouro_sense_sdk::read_local_machine_id(),
                    "machine": ouro_sense_sdk::read_local_machine_name(),
                    // This sense outlives its daemon, and peers watch the agent by this card.
                    "daemonAnswers": daemon_answers,
                    // Each message to this agent starts a turn that somebody may pay for.
                    "modelBilling": model_billing(ctx.agent_file.as_deref()),
                }}
            });
            if daemon_answers {
                ctx.daemon_program.answers();
            } else if let Some(gone) = ctx.daemon_program.gone() {
                card["metadata"]["ouro"]["daemonProgramGone"] = json!(true);
                if let Some(by) = gone.killed_by {
                    card["metadata"]["ouro"]["daemonKilledBy"] = json!(by);
                }
            }
            if ctx.intake.staging_dir.is_some() {
                card["metadata"]["ouro"]["maxAttachmentBytes"] = json!(attachments::MAX_BYTES);
            }
            respond_json(req, 200, &card);
            return;
        }
        respond_json(req, 404, &json!({"error": "not_found"}));
        return;
    }

    if method != Method::Post {
        respond_json(req, 405, &json!({"error": "method_not_allowed"}));
        return;
    }
    let too_large = json!({"error": "payload_too_large"});
    if req.body_length().is_some_and(|n| n > MAX_A2A_REQUEST_BYTES) {
        refuse(req, 413, "payload_too_large", &too_large);
        return;
    }
    let mut body = Vec::new();
    let limit = (MAX_A2A_REQUEST_BYTES as u64).saturating_add(1);
    if req.as_reader().take(limit).read_to_end(&mut body).is_err() {
        refuse(req, 400, "read_failed", &json!({"error": "read_failed"}));
        return;
    }
    if body.len() > MAX_A2A_REQUEST_BYTES {
        refuse(req, 413, "payload_too_large", &too_large);
        return;
    }
    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        refuse(req, 400, "invalid_json", &json!({"error": "invalid_json"}));
        return;
    };
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let method_name = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    if method_name == crate::status::METHOD {
        let (status, reply) = match crate::status::answer(&ctx.intake, &rpc) {
            Ok(sealed) => (200, json!({"jsonrpc": "2.0", "id": id, "result": sealed})),
            Err((status, error)) => (status, json!({"jsonrpc": "2.0", "id": id, "error": error})),
        };
        respond(req, status, reply.to_string(), true);
        return;
    }
    if method_name != "message/send" && method_name != "SendMessage" {
        refuse(
            req,
            400,
            "unsupported_method",
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported method"}}),
        );
        return;
    }

    // Extract sealed `ouro-friends` DataPart. Unsigned plain-text messages are REJECTED at the
    // HTTP edge (no unauthenticated fallthrough!).
    let Some(sealed) = extract_sealed_envelope(&rpc["params"]["message"]) else {
        ctx.intake.telemetry.emit(
            TelemetryEvent::new("sense_a2a", "unsigned_rejected", Level::Warn, now_ms())
                .attr("remote", remote.as_str()),
        );
        refuse(
            req,
            401,
            "unsigned_message",
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": "signed and sealed friends envelope required"}}),
        );
        return;
    };

    match ctx.intake.take(&sealed, "direct") {
        Ok((message, files)) => {
            let mut result = json!({"status": {"state": "TASK_STATE_SUBMITTED"}, "id": message});
            if files > 0 {
                result["acceptedAttachments"] = json!(files);
            }
            respond_json(
                req,
                200,
                &json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        }
        Err((status, reason)) => {
            let (code, said) = match reason {
                UNKNOWN_SENDER => (
                    -32001,
                    "this agent doesn't know you: your key is in neither its peers file nor its friend records, so nothing will answer this message",
                ),
                "host_backpressure" => (-32012, "host backpressure"),
                "host_unavailable" | HOST_UNCONFIRMED => (-32010, "host unavailable"),
                attachments::STAGING_FAILED => {
                    (-32010, "couldn't save the attached files; try again later")
                }
                "attachments_require_a_listed_peer" => (
                    -32001,
                    "add the sender's DID to the receiving agent's peers file before sending files",
                ),
                KEY_CHANGE_UNSAVED => (-32010, "couldn't save your new key"),
                other => (-32001, other),
            };
            let mut error = json!({"code": code, "message": said});
            // Our older builds, and proxies, give the same answer without this, and then the
            // sender can't rule out that the message was taken.
            if code == code::RETRYABLE {
                error["data"] = json!({"may_have_arrived": reason == HOST_UNCONFIRMED});
            }
            // Perhaps sealed to a key this agent has changed: the handoffs lead its sender on.
            if reason == UNSEAL_FAILED
                && let Some(handoffs) = ctx.intake.handler.own_handoffs()
            {
                error["data"] = json!({KEY_HANDOFFS_FIELD: handoffs});
            }
            refuse(
                req,
                status,
                reason,
                &json!({"jsonrpc": "2.0", "id": id, "error": error}),
            );
        }
    }
}

/// `GET /health` for a caller on this machine: `200` when ok, `503` with the same report when
/// not, never cached.
fn respond_health(req: tiny_http::Request, ctx: &ServerContext) {
    let report = ctx
        .intake
        .handler
        .health()
        .report(ctx.intake.client.wait_connected(Duration::ZERO));
    // The fallback keeps every count `ouro-v2 doctor` reads, should the report not serialize.
    let body = serde_json::to_string(&report).unwrap_or_else(|_| {
        format!(
            r#"{{"ok":{},"connected":{},"registered_peers":{},"consecutive_send_failures":{},"rejected_requests":{}}}"#,
            report.ok,
            report.connected,
            report.registered_peers,
            report.consecutive_send_failures,
            report.rejected_requests
        )
    });
    respond(req, if report.ok { 200 } else { 503 }, body, true);
}

/// A loopback peer that names a loopback `Host` (and `Origin`, when it sends one) and came
/// through no proxy: so neither the public endpoint nor a web page's request can read health.
fn is_local(req: &tiny_http::Request) -> bool {
    let header = |name: &'static str| {
        req.headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
    };
    req.remote_addr().is_some_and(|a| is_loopback_ip(a.ip()))
        && !PROXY_HEADERS.iter().any(|name| header(name).is_some())
        && header("Host").is_none_or(is_loopback_host)
        && header("Origin").is_none_or(origin_is_loopback)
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

/// The sealed envelope an A2A message carries.
pub(crate) fn extract_sealed_envelope(message: &Value) -> Option<SealedEnvelope> {
    let parts = message.get("parts")?.as_array()?;
    for part in parts {
        if part.get("kind").and_then(Value::as_str) != Some("data") {
            continue;
        }
        let data = part.get("data")?;
        if let Ok(env) = serde_json::from_value::<SealedEnvelope>(data.clone()) {
            return Some(env);
        }
        if let Some(inner) = data.get("sealedEnvelope")
            && let Ok(env) = serde_json::from_value::<SealedEnvelope>(inner.clone())
        {
            return Some(env);
        }
    }
    None
}

fn respond_json(req: tiny_http::Request, status: u16, body: &Value) {
    respond(req, status, body.to_string(), false);
}

fn respond(req: tiny_http::Request, status: u16, body: String, no_store: bool) {
    let mut resp = Response::from_string(body).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json") {
        resp = resp.with_header(h);
    }
    if no_store && let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

/// Parameters for sending a direct signed+sealed Ed25519/X25519 A2A message to a peer endpoint.
#[derive(Debug, Clone)]
pub struct DirectSendOptions {
    pub to_url: String,
    pub text: String,
    pub agent_name: Option<String>,
    pub conversation_id: Option<String>,
    pub peer_did: Option<String>,
    pub allow_loopback_http: bool,
    pub timeout: Duration,
}

impl DirectSendOptions {
    pub fn new(to_url: impl Into<String>, text: impl Into<String>) -> Self {
        let to_url = to_url.into();
        let allow_loopback_http = is_loopback_http(&to_url);
        Self {
            to_url,
            text: text.into(),
            agent_name: None,
            conversation_id: None,
            peer_did: None,
            allow_loopback_http,
            timeout: Duration::from_secs(30),
        }
    }
}

fn is_loopback_http(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return false;
    };
    u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

fn validate_peer_url(raw: &str, allow_loopback_http: bool) -> Result<url::Url, String> {
    let u = url::Url::parse(raw.trim()).map_err(|e| format!("invalid peer URL `{raw}`: {e}"))?;
    match u.scheme() {
        "https" => Ok(u),
        "http" if allow_loopback_http => {
            if matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
                Ok(u)
            } else {
                Err("plain http is allowed only on loopback peers".into())
            }
        }
        other => Err(format!("unsupported peer URL scheme `{other}`")),
    }
}

pub(crate) fn discover_peer_card(
    agent: &ureq::Agent,
    target: &url::Url,
) -> Result<(String, Option<String>), String> {
    let mut candidates = Vec::new();
    if target.path().ends_with("agent-card.json") {
        candidates.push(target.to_string());
    } else {
        let base = target.to_string();
        let trimmed = base.trim_end_matches('/');
        if target.path() != "/" && !target.path().is_empty() {
            candidates.push(format!("{trimmed}/.well-known/agent-card.json"));
        }
        let origin = target.origin().ascii_serialization();
        candidates.push(format!("{origin}/.well-known/agent-card.json"));
        candidates.push(format!("{origin}/agent-card.json"));
    }
    let mut last_err = String::from("agent card not found");
    for card_url in candidates {
        match agent.get(&card_url).call() {
            Ok(resp) => {
                let text = resp.into_string().unwrap_or_default();
                let card: Value = serde_json::from_str(&text)
                    .map_err(|e| format!("invalid agent card JSON from `{card_url}`: {e}"))?;
                let did = card
                    .get("did")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        card.get("id")
                            .and_then(Value::as_str)
                            .filter(|s| s.starts_with("did:key:"))
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(did) = did {
                    let post_url = card
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    return Ok((did, post_url));
                }
                last_err = format!("agent card at `{card_url}` did not advertise a `did`");
            }
            Err(ureq::Error::Status(code, _)) => {
                last_err = format!("GET `{card_url}` returned HTTP {code}");
            }
            Err(ureq::Error::Transport(t)) => {
                last_err = format!("GET `{card_url}` failed: {t}");
            }
        }
    }
    Err(format!(
        "failed to resolve peer DID from agent card ({last_err}); pass `--to-did <did:key:...>` explicitly"
    ))
}

/// Sends a verified Ed25519-signed and X25519-sealed A2A `message/send` JSON-RPC request directly
/// to a peer URL (auto-discovering the peer's `did:key` via `/.well-known/agent-card.json` when
/// `peer_did` is omitted) and returns the peer's JSON reply.
pub fn send_direct(opts: &DirectSendOptions, identity: &A2AIdentity) -> Result<Value, String> {
    if opts.text.trim().is_empty() {
        return Err("message text must not be empty".into());
    }
    let parsed_url = validate_peer_url(&opts.to_url, opts.allow_loopback_http)?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(opts.timeout)
        .timeout_read(opts.timeout)
        .timeout(opts.timeout)
        .redirects(0)
        .build();

    let (peer_did, post_url) = match &opts.peer_did {
        Some(did) if !did.trim().is_empty() => (did.trim().to_string(), parsed_url.to_string()),
        _ => {
            let (did, card_url) = discover_peer_card(&agent, &parsed_url)?;
            let target = if parsed_url.path().ends_with("agent-card.json") {
                if let Some(u) = card_url
                    && validate_peer_url(&u, opts.allow_loopback_http).is_ok()
                {
                    u
                } else {
                    format!("{}/", parsed_url.origin().ascii_serialization())
                }
            } else {
                parsed_url.to_string()
            };
            (did, target)
        }
    };

    let ed_pub = decode_did_key(&peer_did)
        .ok_or_else(|| format!("peer DID `{peer_did}` is not a valid Ed25519 did:key"))?;
    let x_pub = x25519_public_from_ed25519(&ed_pub)
        .ok_or_else(|| format!("cannot derive X25519 public key for peer DID `{peer_did}`"))?;

    let now = now_ms();
    let mut plain = message_envelope(&identity.did, &opts.text, now);
    if let Some(obj) = plain.as_object_mut() {
        let conversation = opts.conversation_id.as_deref().unwrap_or(&identity.did);
        obj.insert("conversationId".into(), json!(conversation));
        if let Some(name) = opts.agent_name.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("fromAgentName".into(), json!(name));
        }
    }

    let sealed = seal_envelope(&plain, FriendsKind::Message, identity, &peer_did, &x_pub)?;
    let req_id = format!("a2a-send-{now}");
    let rpc_body = message_send_request(&req_id, "message/send", &sealed, &peer_did);

    let resp = agent
        .post(&post_url)
        .set("Content-Type", "application/json")
        .send_string(&rpc_body.to_string());
    match resp {
        Ok(r) => {
            let status = r.status();
            let body = r.into_string().unwrap_or_default();
            let parsed = serde_json::from_str::<Value>(&body)
                .unwrap_or_else(|_| json!({"status": status, "raw": body}));
            Ok(parsed)
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            Err(format!("peer `{post_url}` answered HTTP {code}: {body}"))
        }
        Err(ureq::Error::Transport(t)) => Err(format!("failed contacting `{post_url}`: {t}")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_and_origins_are_recognised() {
        for host in [
            "localhost",
            "LOCALHOST:8443",
            "127.0.0.1",
            "127.9.9.9:80",
            "[::1]",
            "[::1]:8443",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "agent.example.test",
            "agent.example.test:443",
            "10.0.0.1",
            "localhost:x",
            "[::2]:80",
            "[::1",
            "localhost.evil.test",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        assert!(origin_is_loopback("http://localhost:8443"));
        assert!(origin_is_loopback("https://127.0.0.1"));
        for origin in [
            "null",
            "https://agent.example.test",
            "http://localhost/x",
            "http://user@localhost",
            "file://",
        ] {
            assert!(!origin_is_loopback(origin), "{origin}");
        }
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("192.168.1.5".parse().unwrap()));
    }
}
