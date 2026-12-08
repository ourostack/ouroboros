//! `A2ASense` and `A2AHandler`: wires Sense Protocol v1, sealed direct-first outbound delivery
//! with optional `friends-relay` fallback, and clean shutdown.

use crate::SENSE_ID;
use crate::crypto::{
    A2AIdentity, FriendsKind, decode_did_key, seal_envelope, x25519_public_from_ed25519,
};
use crate::relay::RelayClient;
use crate::seen::SeenLedger;
use crate::server::{A2AHttpServer, RateLimitConfig, ServerStartParams};
use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundKind, OutboundParams, RpcError,
    SenseClient, SenseHandler, code, now_ms,
};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: false,
        typing: false,
        reactions: false,
        streaming_edits: false,
        media_upload: false,
        voice_realtime: false,
        composed_ui: false,
        actions: vec![],
    }
}

#[derive(Default)]
pub struct ShutdownSignal {
    done: Mutex<bool>,
    cv: Condvar,
}

impl ShutdownSignal {
    pub fn trigger(&self) {
        *lock(&self.done) = true;
        self.cv.notify_all();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let g = lock(&self.done);
        match self.cv.wait_timeout_while(g, timeout, |d| !*d) {
            Ok((guard, _)) => *guard,
            Err(e) => *e.into_inner().0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PeerEndpoint {
    pub peer_did: String,
    pub direct_url: Option<String>,
    pub relay_handle: Option<String>,
    pub relay_send_credential: Option<String>,
}

#[derive(Debug, Clone)]
pub struct A2AConfig {
    pub agent_name: String,
    pub listen: String,
    pub public_url: String,
    pub rate_limit: RateLimitConfig,
    pub peers: HashMap<String, PeerEndpoint>,
    pub allow_loopback_http: bool,
}

impl A2AConfig {
    pub fn new(agent_name: &str, listen: &str, public_url: &str) -> Self {
        Self {
            agent_name: agent_name.into(),
            listen: listen.into(),
            public_url: public_url.into(),
            rate_limit: RateLimitConfig::default(),
            peers: HashMap::new(),
            allow_loopback_http: false,
        }
    }
}

pub struct A2AHandler {
    identity: A2AIdentity,
    peers: Mutex<HashMap<String, PeerEndpoint>>,
    relay: Option<Arc<RelayClient>>,
    agent: ureq::Agent,
    shutdown: Arc<ShutdownSignal>,
    paused: AtomicBool,
    receipts: Mutex<HashMap<String, DeliveryReceipt>>,
}

impl A2AHandler {
    pub fn new(
        identity: A2AIdentity,
        peers: HashMap<String, PeerEndpoint>,
        relay: Option<Arc<RelayClient>>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(15))
            .timeout(Duration::from_secs(15))
            .redirects(0)
            .build();
        Self {
            identity,
            peers: Mutex::new(peers),
            relay,
            agent,
            shutdown,
            paused: AtomicBool::new(false),
            receipts: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_peer(&self, peer: PeerEndpoint) {
        lock(&self.peers).insert(peer.peer_did.clone(), peer);
    }
}

impl SenseHandler for A2AHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "a2a sense is paused"));
        }
        if !matches!(p.kind, OutboundKind::Message | OutboundKind::StreamFinal) {
            return Ok(DeliveryReceipt {
                external_message_id: format!("a2a-stream-skip:{}", p.idempotency_key),
                delivered_at: now_ms(),
            });
        }
        let peer = lock(&self.peers)
            .get(&p.conversation_id)
            .cloned()
            .ok_or_else(|| {
                RpcError::new(
                    code::TERMINAL,
                    format!("unknown A2A peer `{}`", p.conversation_id),
                )
            })?;
        let ed_pub = decode_did_key(&peer.peer_did).ok_or_else(|| {
            RpcError::new(code::TERMINAL, "peer DID is not a valid Ed25519 did:key")
        })?;
        let x_pub = x25519_public_from_ed25519(&ed_pub)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "cannot derive peer X25519 key"))?;
        let now = now_ms();
        let plain = json!({
            "fromAgentId": self.identity.did,
            "text": p.text,
            "conversationId": p.conversation_id,
            "issuedAtMs": now,
        });
        let sealed = seal_envelope(
            &plain,
            FriendsKind::Message,
            &self.identity,
            &peer.peer_did,
            &x_pub,
        )
        .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e))?;

        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": p.idempotency_key,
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

        let mut delivered_via = None;
        if let Some(url) = &peer.direct_url {
            let resp = self
                .agent
                .post(url)
                .set("Content-Type", "application/json")
                .send_string(&rpc_body.to_string());
            if resp.is_ok() {
                delivered_via = Some(format!("direct:{}", p.idempotency_key));
            }
        }
        if delivered_via.is_none()
            && let (Some(relay), Some(handle), Some(cred)) = (
                &self.relay,
                peer.relay_handle.as_deref(),
                peer.relay_send_credential.as_deref(),
            )
        {
            relay.enqueue_for_peer(handle, cred, &peer.peer_did, &sealed)?;
            delivered_via = Some(format!("relay:{}", p.idempotency_key));
        }

        let ext_id = delivered_via.ok_or_else(|| {
            RpcError::new(
                code::RETRYABLE,
                "peer unreachable directly and no relay configured",
            )
        })?;
        let receipt = DeliveryReceipt {
            external_message_id: ext_id,
            delivered_at: now,
        };
        lock(&self.receipts).insert(p.idempotency_key, receipt.clone());
        Ok(receipt)
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

pub struct A2ASense {
    client: Arc<SenseClient>,
    handler: Arc<A2AHandler>,
    server: Option<A2AHttpServer>,
    identity: A2AIdentity,
    shutdown: Arc<ShutdownSignal>,
}

impl A2ASense {
    pub fn start(
        cfg: A2AConfig,
        sense_token: &str,
        identity: A2AIdentity,
        seen: Arc<dyn SeenLedger>,
        relay: Option<Arc<RelayClient>>,
        host: Arc<dyn Connector>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(A2AHandler::new(
            identity.clone(),
            cfg.peers.clone(),
            relay,
            Arc::clone(&shutdown),
        ));
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            Arc::clone(&handler) as Arc<dyn SenseHandler>,
            Arc::clone(&telemetry),
        ));
        let server = A2AHttpServer::start(ServerStartParams {
            listen: cfg.listen,
            agent_name: cfg.agent_name,
            public_url: cfg.public_url,
            identity: identity.clone(),
            seen,
            rate_limit: cfg.rate_limit,
            client: Arc::clone(&client),
            telemetry,
        })?;
        Ok(Self {
            client,
            handler,
            server: Some(server),
            identity,
            shutdown,
        })
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().map(A2AHttpServer::local_addr)
    }

    pub fn identity(&self) -> &A2AIdentity {
        &self.identity
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    pub fn handler(&self) -> &Arc<A2AHandler> {
        &self.handler
    }

    pub fn wait_for_shutdown(&self) {
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    pub fn stop(mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        self.shutdown.trigger();
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}
