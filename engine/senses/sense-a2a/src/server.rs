//! Hardened HTTP-edge A2A JSON-RPC server:
//! - Serves `GET /.well-known/agent-card.json` & `/agent-card.json` carrying our `did:key`.
//! - Enforces 128 KiB request body cap (HTTP 413) before parsing.
//! - Enforces per-IP token-bucket rate limiting (HTTP 429).
//! - Rejects unsigned/plain-text `message/send` at the HTTP edge (HTTP 401 — zero
//!   unauthenticated fallthrough!).
//! - Unseals X25519 envelope, verifies Ed25519 signature + signed `binding` + freshness +
//!   durable `SeenLedger` replay check BEFORE forwarding `sense.inbound` to host!

use crate::crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, SealedEnvelope, check_envelope_binding,
    decode_did_key, open_sealed_envelope, verify_envelope_signature,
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

/// Verifies a sealed envelope and converts it into Sense Protocol `InboundParams`.
/// Shared by both the HTTP endpoint and the offline relay inbox.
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

    let conversation_id = opened
        .envelope
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&opened.signer_did)
        .to_string();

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
        conversation_id,
        thread_id: None,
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
