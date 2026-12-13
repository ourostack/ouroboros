//! Hardened HTTP-edge A2A JSON-RPC server:
//! - Serves `GET /.well-known/agent-card.json` & `/agent-card.json` carrying our `did:key`.
//! - Enforces 128 KiB request body cap (HTTP 413) before parsing.
//! - Enforces per-IP token-bucket rate limiting (HTTP 429).
//! - Rejects unsigned/plain-text `message/send` at the HTTP edge (HTTP 401 — zero
//!   unauthenticated fallthrough!).
//! - Unseals X25519 envelope, verifies Ed25519 signature + signed `binding` + freshness +
//!   durable `SeenLedger` replay check BEFORE forwarding `sense.inbound` to host!

use crate::crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, FriendsKind, SealedEnvelope,
    check_envelope_binding, decode_did_key, open_sealed_envelope, seal_envelope,
    verify_envelope_signature, x25519_public_from_ed25519,
};
use crate::seen::SeenLedger;
use crate::{MAX_A2A_REQUEST_BYTES, TRANSPORT};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{ClientError, ContentBlock, Decision, InboundParams, SenseClient, now_ms};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server, StatusCode};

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
            max_requests: 60,
            window_ms: 60_000,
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

pub struct ServerContext {
    pub agent_name: String,
    pub public_url: String,
    pub identity: A2AIdentity,
    pub seen: Arc<dyn SeenLedger>,
    pub binding_opts: BindingOptions,
    pub client: Arc<SenseClient>,
    pub telemetry: Arc<dyn TelemetrySink>,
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
    pub public_url: String,
    pub identity: A2AIdentity,
    pub seen: Arc<dyn SeenLedger>,
    pub rate_limit: RateLimitConfig,
    pub client: Arc<SenseClient>,
    pub telemetry: Arc<dyn TelemetrySink>,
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
            identity: params.identity,
            seen: params.seen,
            binding_opts: BindingOptions::default(),
            client: params.client,
            telemetry: params.telemetry,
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

/// Verifies a sealed envelope and converts it into Sense Protocol `InboundParams`.
/// Shared by both the HTTP endpoint and the offline relay inbox. The conversation is the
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
    let opened = open_sealed_envelope(sealed, identity).map_err(|_| (401, "unseal_failed"))?;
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
                return Err((409, "replayed_envelope"));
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

    let content_blocks = if let Some(ans) = opened
        .envelope
        .get("approvalAnswer")
        .and_then(Value::as_object)
    {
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
        if text.is_empty() {
            return Err((400, "empty_message"));
        }
        vec![ContentBlock::Text { text }]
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
        }),
    };
    Ok((params, seen_key))
}

fn serve_one(mut req: tiny_http::Request, ctx: &ServerContext) {
    let path = req.url().split('?').next().unwrap_or("").to_string();
    let remote = req
        .remote_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    if !lock(&ctx.limiter).allow(&remote, now_ms()) {
        respond_json(req, 429, &json!({"error": "rate_limited"}));
        return;
    }

    if *req.method() == Method::Get {
        if path == "/health" {
            respond_json(req, 200, &json!({"ok": true, "did": ctx.identity.did}));
            return;
        }
        if path == "/.well-known/agent-card.json" || path == "/agent-card.json" {
            let card = json!({
                "name": ctx.agent_name,
                "description": "Ouroboros v2 signed A2A agent",
                "version": "2.0.0",
                "did": ctx.identity.did,
                "url": ctx.public_url,
                "supportedInterfaces": [{
                    "url": ctx.public_url,
                    "protocolBinding": "JSONRPC",
                    "protocolVersion": "1.0"
                }],
                "capabilities": {"streaming": false, "pushNotifications": false},
                "defaultInputModes": ["application/json"],
                "defaultOutputModes": ["application/json"],
                "skills": []
            });
            respond_json(req, 200, &card);
            return;
        }
        respond_json(req, 404, &json!({"error": "not_found"}));
        return;
    }

    if *req.method() != Method::Post {
        respond_json(req, 405, &json!({"error": "method_not_allowed"}));
        return;
    }
    if req.body_length().is_some_and(|n| n > MAX_A2A_REQUEST_BYTES) {
        respond_json(req, 413, &json!({"error": "payload_too_large"}));
        return;
    }
    let mut body = Vec::new();
    let limit = (MAX_A2A_REQUEST_BYTES as u64).saturating_add(1);
    if req.as_reader().take(limit).read_to_end(&mut body).is_err() {
        respond_json(req, 400, &json!({"error": "read_failed"}));
        return;
    }
    if body.len() > MAX_A2A_REQUEST_BYTES {
        respond_json(req, 413, &json!({"error": "payload_too_large"}));
        return;
    }
    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        respond_json(req, 400, &json!({"error": "invalid_json"}));
        return;
    };
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let method_name = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    if method_name != "message/send" && method_name != "SendMessage" {
        respond_json(
            req,
            400,
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported method"}}),
        );
        return;
    }

    // Extract sealed `ouro-friends` DataPart. Unsigned plain-text messages are REJECTED at the
    // HTTP edge (no unauthenticated fallthrough!).
    let Some(sealed) = extract_sealed_envelope(&rpc) else {
        ctx.telemetry.emit(
            TelemetryEvent::new("sense_a2a", "unsigned_rejected", Level::Warn, now_ms())
                .attr("remote", remote.as_str()),
        );
        respond_json(
            req,
            401,
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": "signed and sealed friends envelope required"}}),
        );
        return;
    };

    let now = now_ms();
    let (inbound, seen_key) = match verify_and_build_inbound(
        &sealed,
        &ctx.identity,
        ctx.seen.as_ref(),
        &ctx.binding_opts,
        now,
        "direct",
    ) {
        Ok(ok) => ok,
        Err((status, reason)) => {
            ctx.telemetry.emit(
                TelemetryEvent::new("sense_a2a", "envelope_rejected", Level::Warn, now)
                    .attr("reason", reason),
            );
            respond_json(
                req,
                status,
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": reason}}),
            );
            return;
        }
    };

    match ctx.client.send_inbound(&inbound) {
        Ok(_) => {
            // Mark seen ONLY after cryptographic verification & host intake acceptance.
            ctx.seen.mark_seen(&seen_key, now);
            respond_json(
                req,
                200,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "status": {"state": "TASK_STATE_SUBMITTED"},
                        "id": inbound.idempotency_key
                    }
                }),
            );
        }
        Err(ClientError::Backpressure) => {
            respond_json(
                req,
                429,
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32012, "message": "host backpressure"}}),
            );
        }
        Err(_) => {
            respond_json(
                req,
                503,
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32010, "message": "host unavailable"}}),
            );
        }
    }
}

fn extract_sealed_envelope(rpc: &Value) -> Option<SealedEnvelope> {
    let parts = rpc
        .get("params")?
        .get("message")?
        .get("parts")?
        .as_array()?;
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
    let mut resp = Response::from_string(body.to_string()).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json") {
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

fn discover_peer_card(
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
    let mut plain = json!({
        "fromAgentId": identity.did,
        "text": opts.text,
        "conversationId": opts.conversation_id.as_deref().unwrap_or(&identity.did),
        "issuedAtMs": now,
    });
    if let (Some(name), Some(obj)) = (
        opts.agent_name.as_deref().filter(|s| !s.trim().is_empty()),
        plain.as_object_mut(),
    ) {
        obj.insert("fromAgentName".into(), json!(name));
    }

    let sealed = seal_envelope(&plain, FriendsKind::Message, identity, &peer_did, &x_pub)?;
    let req_id = format!("a2a-send-{now}");
    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "message/send",
        "params": {
            "message": {
                "kind": "message",
                "role": "ROLE_AGENT",
                "parts": [{
                    "kind": "data",
                    "data": sealed,
                }]
            }
        }
    });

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
