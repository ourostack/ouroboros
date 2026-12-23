//! `A2ASense` and `A2AHandler`: wires Sense Protocol v1, sealed direct-first outbound delivery
//! with optional `friends-relay` fallback, and clean shutdown.
//!
//! A direct send is judged by the peer's JSON-RPC answer, on any HTTP status. A `result` means
//! the peer took the message (unless its task was rejected, failed or canceled); an `error`
//! means it refused, and a refusal is never relayed. Anything else (no connection, a timeout,
//! a tunnel or proxy page) means the peer was not reached, and the same sealed bytes go to its
//! relay inbox when it has one, so a copy that did arrive is dropped by the peer's seen ledger.
//! A message's id is built from its idempotency key and its text, so the same holds for a later
//! retry. A peer that answers `replayed_envelope` took the message before.
//!
//! Every message the sense tries to deliver is counted for `GET /health` ([`crate::health`]):
//! one its peer or the peer's relay inbox took clears the run of failures, and one neither
//! took (a refusal, no answer and no relay) extends it. An answer to a sender with no way back
//! is not tried, so it counts as neither.

use crate::SENSE_ID;
use crate::crypto::{
    A2AIdentity, FriendsKind, SealedEnvelope, decode_did_key, message_envelope, message_id,
    message_send_request, seal_envelope_as, x25519_public_from_ed25519,
};
use crate::handoff::{self, KEY_HANDOFFS_FIELD, KeyHandoff, PeerFiles};
use crate::health::{A2AHealth, A2AHealthReport};
use crate::relay::RelayClient;
use crate::seen::SeenLedger;
use crate::server::{
    A2AHttpServer, REPLAYED, RateLimitConfig, ServerStartParams, valid_conversation_id,
};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundKind, OutboundParams, RpcError,
    SenseClient, SenseHandler, code, now_ms,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Gateway answers that can come after the request reached the peer: a bad gateway after the
/// peer failed mid-turn, a gateway timeout, and Cloudflare's origin errors and timeouts.
const MAY_HAVE_ARRIVED_STATUSES: [u16; 7] = [502, 504, 520, 521, 522, 523, 524];
/// JSON-RPC "method not found": the peer speaks the A2A 1.0 name, `SendMessage`.
const METHOD_NOT_FOUND: i64 = -32601;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn event(name: &'static str, level: Level) -> TelemetryEvent {
    TelemetryEvent::new("sense_a2a", name, level, now_ms())
}

/// What a direct send came to.
enum Direct {
    /// The peer took the message; `state` is the task state it reported.
    Accepted { state: String },
    /// The peer answered and did not take it: `code` and `reason` are its own.
    Refused { code: i64, reason: String },
    /// No answer from the peer itself.
    NotReached {
        detail: String,
        may_have_arrived: bool,
    },
}

/// Failures that prove the request never left this machine.
fn never_sent(kind: ureq::ErrorKind) -> bool {
    use ureq::ErrorKind as K;
    matches!(
        kind,
        K::InvalidUrl
            | K::UnknownScheme
            | K::Dns
            | K::InsecureRequestHttpsOnly
            | K::ConnectionFailed
            | K::InvalidProxyUrl
            | K::ProxyConnect
            | K::ProxyUnauthorized
    )
}

/// The peer's JSON-RPC answer, when the body is one. On a success status it must answer this
/// request; an error status may carry a `null` id, from a peer that could not read the request.
fn json_rpc_answer(status: u16, body: &str, id: &str) -> Option<Result<Value, (i64, String)>> {
    let answer: Value = serde_json::from_str(body).ok()?;
    if answer.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    let answered = answer.get("id");
    let ours = answered.and_then(Value::as_str) == Some(id);
    let anonymous = answered.is_none_or(Value::is_null);
    if !ours && !(status >= 300 && anonymous) {
        return None;
    }
    if let Some(error) = answer.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(code::INTERNAL_ERROR);
        let reason = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no reason given");
        return Some(Err((code, reason.to_string())));
    }
    answer.get("result").cloned().map(Ok)
}

/// The address of the agent card served at `public_url`'s origin.
fn own_card_url(public_url: &str) -> Option<String> {
    let card = url::Url::parse(public_url).ok()?;
    Some(card.join("/.well-known/agent-card.json").ok()?.into())
}

/// A JSON-RPC `result`: the message was taken unless the task it started was turned down.
fn judge_result(result: &Value) -> Direct {
    let task = result.get("task").unwrap_or(result);
    let state = match task.pointer("/status/state").and_then(Value::as_str) {
        Some(state) => state.to_string(),
        None if task.get("kind").and_then(Value::as_str) == Some("message") => "message".into(),
        None => "unknown".into(),
    };
    let plain = state.trim_start_matches("TASK_STATE_").to_ascii_lowercase();
    let reason = match plain.as_str() {
        "rejected" => "rejected the message",
        "failed" => "could not process the message",
        "canceled" | "cancelled" => "canceled the message",
        _ => return Direct::Accepted { state },
    };
    Direct::Refused {
        code: code::TERMINAL,
        reason: format!("{reason} (task state `{state}`)"),
    }
}

/// A2A carries whole messages only: no threads, typing, edits or media.
pub fn capabilities() -> Capabilities {
    Capabilities::default()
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
    /// The daemon's board file (see [`crate::peers::board_for`]).
    pub board_file: Option<std::path::PathBuf>,
    /// The files to move when a trusted peer changes its key; without them no key change is followed.
    pub peer_files: Option<PeerFiles>,
    /// The handoffs between this agent's own keys, sent with every message so peers follow.
    pub own_handoffs: Vec<KeyHandoff>,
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
            board_file: None,
            peer_files: None,
            own_handoffs: Vec::new(),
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
    telemetry: Arc<dyn TelemetrySink>,
    paused: AtomicBool,
    receipts: Mutex<HashMap<String, DeliveryReceipt>>,
    health: Arc<A2AHealth>,
    /// The address peers reach this sense at, once it serves it.
    public_url: std::sync::OnceLock<String>,
    board_file: std::sync::OnceLock<std::path::PathBuf>,
    peer_files: std::sync::OnceLock<PeerFiles>,
    own_handoffs: std::sync::OnceLock<Vec<KeyHandoff>>,
}

impl A2AHandler {
    pub fn new(
        identity: A2AIdentity,
        peers: HashMap<String, PeerEndpoint>,
        relay: Option<Arc<RelayClient>>,
        shutdown: Arc<ShutdownSignal>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(15))
            .timeout(Duration::from_secs(15))
            .redirects(0)
            .build();
        let health = Arc::new(A2AHealth::new());
        health.set_registered_peers(peers.len());
        for peer in peers.values() {
            register_credential(&health, peer);
        }
        Self {
            identity,
            peers: Mutex::new(peers),
            relay,
            agent,
            shutdown,
            telemetry,
            paused: AtomicBool::new(false),
            receipts: Mutex::new(HashMap::new()),
            health,
            public_url: std::sync::OnceLock::new(),
            board_file: std::sync::OnceLock::new(),
            peer_files: std::sync::OnceLock::new(),
            own_handoffs: std::sync::OnceLock::new(),
        }
    }

    /// The address peers reach this sense at; set once at start.
    pub fn set_public_url(&self, url: &str) {
        let _ = self.public_url.set(url.into());
    }

    /// Where the daemon leaves the board Family peers get; set once at start.
    pub fn set_board_file(&self, file: std::path::PathBuf) {
        let _ = self.board_file.set(file);
    }

    /// The files that say who a peer is; set once at start.
    pub fn set_peer_files(&self, files: PeerFiles) {
        let _ = self.peer_files.set(files);
    }

    /// The handoffs between this agent's own keys; set once at start.
    pub fn set_own_handoffs(&self, handoffs: Vec<KeyHandoff>) {
        let _ = self.own_handoffs.set(handoffs);
    }

    /// Follows the key change `did`'s verified message carried, before its trust is looked up.
    pub(crate) fn follow_key_change(&self, did: &str, carried: &Value) {
        let Some(files) = self.peer_files.get() else {
            return;
        };
        let mut peers = lock(&self.peers);
        match handoff::follow(files, did, carried) {
            Ok(None) => {}
            Ok(Some(old)) => {
                if let Some(mut peer) = peers.remove(&old) {
                    peer.peer_did = did.to_owned();
                    peers.entry(did.to_owned()).or_insert(peer);
                }
                self.telemetry.emit(
                    event("a2a_key_change_followed", Level::Info)
                        .attr("old_did", old.as_str())
                        .attr("new_did", did),
                );
            }
            Err(why) => self.telemetry.emit(
                event("a2a_key_change_refused", Level::Warn)
                    .attr("new_did", did)
                    .attr("reason", why.as_str()),
            ),
        }
    }

    pub fn register_peer(&self, peer: PeerEndpoint) {
        register_credential(&self.health, &peer);
        let mut peers = lock(&self.peers);
        peers.insert(peer.peer_did.clone(), peer);
        self.health.set_registered_peers(peers.len());
    }

    /// Whether `did` is in the peers file.
    pub fn knows(&self, did: &str) -> bool {
        lock(&self.peers).contains_key(did)
    }

    /// The counters `GET /health` reports: this handler's sends and peer count.
    pub fn health(&self) -> &Arc<A2AHealth> {
        &self.health
    }

    /// Posts the sealed message as `message/send`, and once more as `SendMessage` when the
    /// peer does not know the first name.
    fn post_direct(&self, url: &str, did: &str, id: &str, sealed: &SealedEnvelope) -> Direct {
        let mut method = "message/send";
        loop {
            let mut body = message_send_request(id, method, sealed, did);
            // Lets a peer that refuses this sender say which DID it has for this address. Never sent
            // through a relay.
            if let Some(card) = self.public_url.get().and_then(|url| own_card_url(url)) {
                body["params"]["message"]["metadata"] = json!({"senderCardUrl": card});
            }
            let sent = self
                .agent
                .post(url)
                .set("Content-Type", "application/json")
                .send_string(&body.to_string());
            let (status, text) = match sent {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(ureq::Error::Status(status, r)) => {
                    (status, r.into_string().unwrap_or_default())
                }
                Err(ureq::Error::Transport(t)) => {
                    return Direct::NotReached {
                        detail: t.to_string(),
                        may_have_arrived: !never_sent(t.kind()),
                    };
                }
            };
            match json_rpc_answer(status, &text, id) {
                Some(Err((METHOD_NOT_FOUND, _))) if method == "message/send" => {
                    method = "SendMessage";
                }
                // It took this message before: it remembers only what its host accepted. An agent
                // on the v1 engine also says "replayed" of what it refused, so that is a refusal.
                Some(Err((_, reason))) if reason == REPLAYED => {
                    return Direct::Accepted { state: reason };
                }
                Some(Err((code, reason))) => return Direct::Refused { code, reason },
                Some(Ok(result)) => return judge_result(&result),
                None => {
                    return Direct::NotReached {
                        detail: format!("HTTP {status} that is not a JSON-RPC answer"),
                        may_have_arrived: MAY_HAVE_ARRIVED_STATUSES.contains(&status),
                    };
                }
            }
        }
    }

    fn settle(&self, key: String, external_message_id: String, now: u64) -> DeliveryReceipt {
        let receipt = DeliveryReceipt {
            external_message_id,
            delivered_at: now,
        };
        lock(&self.receipts).insert(key, receipt.clone());
        receipt
    }
}

/// A peer's relay send credential is a secret: a refused request's path never repeats it.
fn register_credential(health: &A2AHealth, peer: &PeerEndpoint) {
    if let Some(credential) = &peer.relay_send_credential {
        health.register_secret(credential);
    }
}

impl SenseHandler for A2AHandler {
    /// Fetches this sense's own agent card from its public address, the way a peer does, and
    /// checks it names this sense's `did`.
    fn probe(&self) -> Result<String, RpcError> {
        let Some(public) = self.public_url.get() else {
            return Err(RpcError::new(code::UNSUPPORTED, "not serving yet"));
        };
        let url = url::Url::parse(public).map_err(|e| {
            RpcError::new(code::TERMINAL, format!("bad public URL `{public}`: {e}"))
        })?;
        // A machine whose own resolver can't see its public name (Tailscale in userspace
        // networking has no MagicDNS) can't stand in for a peer; say so instead of failing.
        let host = url.host_str().unwrap_or_default();
        let port = url.port_or_known_default().unwrap_or(443);
        if std::net::ToSocketAddrs::to_socket_addrs(&(host, port)).is_err() {
            return Ok(format!(
                "peers' view unchecked: this machine can't resolve {host}, so it can't fetch its own card the way a peer does"
            ));
        }
        let (did, _) = crate::server::discover_peer_card(&self.agent, &url).map_err(|e| {
            RpcError::new(
                code::RETRYABLE,
                format!("peers can't reach this sense: {e}"),
            )
        })?;
        if did == self.identity.did {
            Ok(format!(
                "peers reach this sense: its agent card at {public} answers"
            ))
        } else {
            Err(RpcError::new(
                code::TERMINAL,
                format!(
                    "{public} serves another agent's card ({did}), so peers reach someone else"
                ),
            ))
        }
    }

    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "a2a sense is paused"));
        }
        // A sender with no peers-file entry (a watchdog that only notifies) left no way back, so
        // it expects no answer: the turn's answer and the host's notices (`out:`, `notice:`) are
        // set down here, never tried and never reported lost. A deliberate send still fails.
        let answer =
            p.idempotency_key.starts_with("out:") || p.idempotency_key.starts_with("notice:");
        let skip = match p.kind {
            _ if answer && !lock(&self.peers).contains_key(&p.conversation_id) => "no-reply",
            OutboundKind::Message | OutboundKind::StreamFinal => "",
            _ => "stream-skip",
        };
        if !skip.is_empty() {
            return Ok(DeliveryReceipt {
                external_message_id: format!("a2a-{skip}:{}", p.idempotency_key),
                delivered_at: now_ms(),
            });
        }
        let delivered = self.deliver(p);
        match &delivered {
            Ok(_) => self.health.record_send_ok(now_ms()),
            Err(_) => self.health.record_send_failure(now_ms()),
        }
        delivered
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

impl A2AHandler {
    /// Seals a message for its peer and delivers it directly, else through the peer's relay.
    fn deliver(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let peer = lock(&self.peers)
            .get(&p.conversation_id)
            .cloned()
            .ok_or_else(|| {
                let who = &p.conversation_id;
                let to = "the peers file (--peers-file, or <state>/senses/a2a/peers.json)";
                let why = format!("A2A peer `{who}` has no url or relay contact: add it to {to}");
                RpcError::new(code::TERMINAL, why)
            })?;
        let ed_pub = decode_did_key(&peer.peer_did).ok_or_else(|| {
            RpcError::new(code::TERMINAL, "peer DID is not a valid Ed25519 did:key")
        })?;
        let x_pub = x25519_public_from_ed25519(&ed_pub)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "cannot derive peer X25519 key"))?;
        let now = now_ms();
        let mut plain = message_envelope(&self.identity.did, &p.text, now);
        // The thread is the peer's own conversation id: sending it back keeps the reply in
        // that conversation. The conversation is the peer, which it knows already.
        if let (Some(thread), Some(fields)) = (
            p.thread_id.as_deref().filter(|t| valid_conversation_id(t)),
            plain.as_object_mut(),
        ) {
            fields.insert("conversationId".into(), json!(thread));
        }
        // What this agent is working on, for a Family peer: signed and sealed with the message.
        let board = self.board_file.get();
        if let (Some(board), Some(fields)) = (
            board.and_then(|file| crate::peers::board_for(file, &peer.peer_did)),
            plain.as_object_mut(),
        ) {
            fields.insert("board".into(), board);
        }
        let handoffs = self.own_handoffs.get().filter(|h| !h.is_empty());
        if let (Some(handoffs), Some(fields)) = (handoffs, plain.as_object_mut()) {
            fields.insert(KEY_HANDOFFS_FIELD.into(), json!(handoffs));
        }
        let sealed = seal_envelope_as(
            &plain,
            FriendsKind::Message,
            &self.identity,
            &peer.peer_did,
            &x_pub,
            &message_id(
                &self.identity.did,
                &peer.peer_did,
                &p.idempotency_key,
                &p.text,
            ),
        )
        .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e))?;

        let did = peer.peer_did.as_str();
        let key = p.idempotency_key;

        let mut unreached = None;
        if let Some(url) = &peer.direct_url {
            match self.post_direct(url, did, &key, &sealed) {
                Direct::Accepted { state } => {
                    self.telemetry.emit(
                        event("a2a_delivered", Level::Info)
                            .attr("rung", "direct")
                            .attr("state", state.as_str()),
                    );
                    return Ok(self.settle(key.clone(), format!("direct:{key}"), now));
                }
                Direct::Refused {
                    code: peer_code,
                    reason,
                } => {
                    // The peer answered, so it was reached: relaying would only ask again.
                    let busy = matches!(peer_code, code::BACKPRESSURE | code::RETRYABLE);
                    self.telemetry.emit(
                        event("a2a_refused", Level::Warn)
                            .attr("peer_code", peer_code)
                            .attr("reason", reason.as_str()),
                    );
                    let mut err = if busy {
                        RpcError::new(
                            code::RETRYABLE,
                            format!(
                                "peer `{did}` at {url} is busy and did not take the message: {reason}"
                            ),
                        )
                    } else {
                        RpcError::new(
                            code::TERMINAL,
                            format!("peer `{did}` at {url} refused the message: {reason}"),
                        )
                    };
                    err.data = Some(json!({"verdict": "refused", "peer_code": peer_code}));
                    return Err(err);
                }
                Direct::NotReached {
                    detail,
                    may_have_arrived,
                } => unreached = Some((detail, may_have_arrived)),
            }
        }
        let (detail, may_have_arrived) =
            unreached.unwrap_or_else(|| ("it has no url".into(), false));
        let fate = if may_have_arrived {
            "it may have been delivered"
        } else {
            "it was not delivered"
        };

        let contact = peer
            .relay_handle
            .as_deref()
            .zip(peer.relay_send_credential.as_deref());
        let (Some(relay), Some((handle, credential))) = (&self.relay, contact) else {
            let why = if contact.is_some() {
                "this sense has no relay configured to queue it at the peer's relay inbox"
            } else {
                "the peer has shared no relay contact to queue it for later"
            };
            let mut err = RpcError::new(
                code::RETRYABLE,
                format!("peer `{did}` not reachable directly ({detail}); {fate}, and {why}"),
            );
            err.data = Some(json!({"verdict": "unreached", "may_have_arrived": may_have_arrived}));
            return Err(err);
        };
        // The same sealed bytes: if the direct copy did arrive, the peer drops this one.
        if let Err(mut err) = relay.enqueue_for_peer(handle, credential, did, &sealed) {
            err.message = format!(
                "peer `{did}` not reachable directly ({detail}) or through its relay ({}); {fate}",
                err.message
            );
            err.data = Some(json!({"verdict": "unreached", "may_have_arrived": may_have_arrived}));
            return Err(err);
        }
        self.telemetry.emit(
            event("a2a_delivered", Level::Info)
                .attr("rung", "relay")
                .attr("direct_may_have_arrived", may_have_arrived),
        );
        Ok(self.settle(key.clone(), format!("relay:{key}"), now))
    }
}

/// Says at startup who can be messaged, so a missing peer directory shows up before the
/// first reply fails.
fn report_peers(
    peers: &HashMap<String, PeerEndpoint>,
    has_relay: bool,
    telemetry: &dyn TelemetrySink,
) {
    let direct = peers.values().filter(|p| p.direct_url.is_some()).count();
    let relayed = peers.values().filter(|p| p.relay_handle.is_some()).count();
    telemetry.emit(
        event("peers_loaded", Level::Info)
            .attr("count", peers.len())
            .attr("direct", direct)
            .attr("relay", relayed),
    );
    if peers.is_empty() {
        telemetry.emit(event("no_peers", Level::Warn).attr(
            "detail",
            "no peers are configured, so replies to other agents cannot be sent; pass \
             --peers-file or add <state>/senses/a2a/peers.json",
        ));
    }
    if relayed > 0 && !has_relay {
        telemetry.emit(
            event("relay_not_configured", Level::Warn)
                .attr("peers", relayed)
                .attr(
                    "detail",
                    "some peers have a relay contact, but this sense has no relay configured, \
                     so they are reached directly or not at all",
                ),
        );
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
        report_peers(&cfg.peers, relay.is_some(), telemetry.as_ref());
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(A2AHandler::new(
            identity.clone(),
            cfg.peers.clone(),
            relay,
            Arc::clone(&shutdown),
            Arc::clone(&telemetry),
        ));
        handler.set_public_url(&cfg.public_url);
        if let Some(file) = cfg.board_file {
            handler.set_board_file(file);
        }
        if let Some(files) = cfg.peer_files {
            handler.set_peer_files(files);
        }
        handler.set_own_handoffs(cfg.own_handoffs);
        let health = handler.health();
        health.register_secret(sense_token);
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            Arc::clone(&handler) as Arc<dyn SenseHandler>,
            Arc::clone(&telemetry),
        ));
        health.publish_to(&client);
        let server = A2AHttpServer::start(ServerStartParams {
            listen: cfg.listen,
            agent_name: cfg.agent_name,
            public_url: cfg.public_url,
            identity: identity.clone(),
            seen,
            rate_limit: cfg.rate_limit,
            client: Arc::clone(&client),
            telemetry,
            handler: Arc::clone(&handler),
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

    /// What `GET /health` would answer now.
    pub fn health(&self) -> A2AHealthReport {
        self.handler
            .health()
            .report(self.client.wait_connected(Duration::ZERO))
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
