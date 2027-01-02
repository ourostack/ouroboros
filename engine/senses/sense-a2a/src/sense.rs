//! `A2ASense` and `A2AHandler`: wires Sense Protocol v1, sealed direct-first outbound delivery
//! with a relay for the peers it can't reach that way ([`crate::relay`]), and clean shutdown.
//!
//! A direct send is judged by the peer's JSON-RPC answer, on any HTTP status. A `result` means
//! the peer took the message (unless its task was rejected, failed or canceled); an `error`
//! means it refused, and a refusal is never relayed. Anything else (no connection, a timeout,
//! a tunnel or proxy page) leaves delivery uncertain unless nothing was sent. Only a definitely
//! unsent request goes to the relay; an uncertain send is recorded and never blindly replayed.
//! A message's id is built from its idempotency key and its text, so the same holds for a later
//! retry. A peer that answers `replayed_envelope` took the message before.
//!
//! Every message the sense tries to deliver is counted for `GET /health` ([`crate::health`]):
//! one its peer or the relay took clears the run of failures, and one neither
//! took (a refusal, no answer and no relay) extends it. An answer to a sender with no way back
//! is not tried, so it counts as neither.

use crate::crypto::{
    A2AIdentity, FriendsKind, SealedEnvelope, decode_did_key, message_envelope, message_id,
    message_send_request, random_id, seal_envelope_as, x25519_public_from_ed25519,
};
use crate::handoff::{self, KEY_HANDOFFS_FIELD, KeyHandoff, NotFollowed, PeerFiles};
use crate::health::{A2AHealth, A2AHealthReport};
use crate::program::DaemonProgram;
use crate::relay::{self, RelayClient};
use crate::seen::SeenLedger;
use crate::server::{
    A2AHttpServer, Intake, REPLAYED, RateLimitConfig, ServerStartParams, valid_conversation_id,
};
use crate::{MAX_A2A_REQUEST_BYTES, SENSE_ID, TRANSPORT, attachments};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    A2aMessageStatus, AskedBy, Capabilities, ClientConfig, DeliveryReceipt, HostMeta, OffsetFile,
    OutboundKind, OutboundParams, RpcError, SAME_KEY_RETRY, SenseClient, SenseHandler, code,
    current_did, now_ms, past_dids,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// Failures that can come after the request reached the peer: a crash while handling it, a bad
/// gateway after the peer failed mid-turn, a gateway timeout, and Cloudflare's origin errors.
const MAY_HAVE_ARRIVED_STATUSES: [u16; 8] = [500, 502, 504, 520, 521, 522, 523, 524];
/// The JSON-RPC errors a peer answers with before it takes a message. Any other, such as v1's
/// `-32000`, can also follow one it took.
const NOT_TAKEN: [i64; 9] = [
    code::PARSE_ERROR,
    code::INVALID_REQUEST,
    code::METHOD_NOT_FOUND,
    code::INVALID_PARAMS,
    code::UNAUTHENTICATED,
    code::FORBIDDEN,
    code::REPLAY,
    code::UNSUPPORTED,
    code::RETRYABLE,
];
/// JSON-RPC "method not found": the peer speaks the A2A 1.0 name, `SendMessage`.
const METHOD_NOT_FOUND: i64 = -32601;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a message may have been taken by whoever it was sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arrival {
    /// It certainly wasn't.
    No,
    /// They turned it away, but older builds and proxies also answer so after taking one. The
    /// same key may go again, as a peer drops a key it has.
    Doubtful,
    /// Nothing rules it out, so it's never sent again on its own.
    Possible,
}

impl Arrival {
    /// What HTTP `status` says without a readable verdict.
    pub(crate) fn after(status: u16) -> Self {
        match status {
            408 => Self::Possible,
            400..=499 => Self::No,
            _ => Self::Possible,
        }
    }

    pub(crate) fn cut_off(kind: ureq::ErrorKind) -> Self {
        if never_sent(kind) {
            Self::No
        } else {
            Self::Possible
        }
    }

    fn possible(self) -> bool {
        self != Self::No
    }

    /// Tells the daemon, which decides on another try by it.
    fn record(self, data: &mut Value) {
        data["may_have_arrived"] = json!(self.possible());
        if self == Self::Doubtful {
            data[SAME_KEY_RETRY] = json!(true);
        }
    }
}

/// An error found before anything was sent, or a refusal that says nothing was taken.
fn not_taken(code: i64, why: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(code, why);
    err.data = Some(json!({"may_have_arrived": false}));
    err
}

fn event(name: &'static str, level: Level) -> TelemetryEvent {
    TelemetryEvent::new("sense_a2a", name, level, now_ms())
}

/// What a direct send came to.
enum Direct {
    /// The peer took the message; `state` is the task state it reported.
    Accepted { state: String, files: Option<u64> },
    /// A legacy A2A server rejects requests over 128 KiB before reading any part.
    LegacySizeRefusal,
    /// The peer answered and did not take it: `code` and `reason` are its own.
    Refused {
        code: i64,
        reason: String,
        whole_busy: bool,
        arrival: Arrival,
        /// The key changes it says it made since.
        handoffs: Value,
    },
    /// No answer from the peer itself.
    NotReached { detail: String, arrival: Arrival },
}

/// Failures that prove the request never left this machine.
pub(crate) fn never_sent(kind: ureq::ErrorKind) -> bool {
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
fn json_rpc_answer(status: u16, body: &str, id: &str) -> Option<Direct> {
    match rpc_result(status, body, id)? {
        Ok(result) => Some(judge_result(&result)),
        Err(error) => {
            let code = error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(code::INTERNAL_ERROR);
            let reason = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no reason given");
            let handoffs = error["data"][KEY_HANDOFFS_FIELD].clone();
            let whole_busy = status == 429
                && code == code::BACKPRESSURE
                && serde_json::from_str::<Value>(body).ok()
                    == Some(
                        json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":reason}}),
                    );
            let told = &error["data"]["may_have_arrived"];
            let arrival = if whole_busy {
                Arrival::No
            } else if *told == true
                || MAY_HAVE_ARRIVED_STATUSES.contains(&status)
                || !NOT_TAKEN.contains(&code)
                || (code == code::REPLAY && reason.contains("replayed"))
            {
                Arrival::Possible
            } else if *told != false && (code == code::RETRYABLE || matches!(status, 408 | 500..)) {
                Arrival::Doubtful
            } else {
                Arrival::No
            };
            Some(Direct::Refused {
                code,
                reason: reason.to_string(),
                handoffs,
                whole_busy,
                arrival,
            })
        }
    }
}

pub(crate) fn rpc_result(status: u16, body: &str, id: &str) -> Option<Result<Value, Value>> {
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
        return Some(Err(error.clone()));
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
        _ => {
            return Direct::Accepted {
                state,
                files: result["acceptedAttachments"].as_u64(),
            };
        }
    };
    Direct::Refused {
        code: code::TERMINAL,
        whole_busy: false,
        // A task that failed or was canceled was taken first.
        arrival: match plain.as_str() {
            "rejected" => Arrival::No,
            _ => Arrival::Possible,
        },
        reason: format!("{reason} (task state `{state}`)"),
        handoffs: Value::Null,
    }
}

/// A peer's conversation id travels as the thread on each whole message.
pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: true,
        media_upload: true,
        ..Capabilities::default()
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

/// How long a direct try may take when there is a relay to turn to. The daemon waits 15 s for a
/// send, so a peer that hangs has to leave the relay its share. Lane
/// messages-without-a-direct-route chose 8 s on 2026-12-24 for that sum; it is not measured.
pub(crate) const DIRECT_BEFORE_RELAY: Duration = Duration::from_secs(8);

/// How soon a peer that hasn't answered is told again of this agent's key change. The wait doubles
/// each time up to [`TELL_AGAIN_AT_MOST`]. Lane a2a-peer-speaks-first chose both on 2026-12-24, not
/// from measured times: a restarting peer hears within a minute, and one that stays away costs 24
/// small requests a day.
const TELL_AGAIN: Duration = Duration::from_secs(10);
const TELL_AGAIN_AT_MOST: Duration = Duration::from_secs(3600);

/// What a signed message says of its sender's [`A2AHandler::model_billing`]. A peer that only a relay
/// reaches can't read the card that says it too.
pub(crate) const MODEL_BILLING_FIELD: &str = "modelBilling";

#[derive(Debug, Clone)]
pub struct PeerEndpoint {
    pub peer_did: String,
    /// What people call it.
    pub name: Option<String>,
    pub direct_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct A2AConfig {
    pub agent_name: String,
    pub listen: String,
    /// The address peers reach this sense at; `None` when they reach it only through a relay.
    pub public_url: Option<String>,
    pub rate_limit: RateLimitConfig,
    pub peers: HashMap<String, PeerEndpoint>,
    /// The file `peers` came from, read again when it changes. It needn't exist yet.
    pub peers_file: Option<std::path::PathBuf>,
    /// The daemon's board file (see [`crate::peers::board_for`]).
    pub board_file: Option<std::path::PathBuf>,
    /// The `agent.json` whose `senses.a2a.modelBilling` the card and each message give.
    pub agent_file: Option<PathBuf>,
    /// The private directory for inbound files. Without it, accept text only.
    pub staging_dir: Option<std::path::PathBuf>,
    /// Where pending and confirmed outbound receipts are kept across restarts.
    pub outbound_receipts_file: Option<PathBuf>,
    /// The files to move when a trusted peer changes its key; without them no key change is followed.
    pub peer_files: Option<PeerFiles>,
    /// The handoffs between this agent's own keys, sent with every message so peers follow.
    pub own_handoffs: Vec<KeyHandoff>,
    /// How often the relay is read.
    pub collect_every: Duration,
    /// How soon a peer that hasn't answered is told again of this agent's key change.
    pub tell_again: Duration,
    /// Where the daemon's program should be, for the card to say when it is gone.
    pub daemon_program: Arc<DaemonProgram>,
}

impl A2AConfig {
    pub fn new(agent_name: &str, listen: &str, public_url: &str) -> Self {
        Self {
            agent_name: agent_name.into(),
            listen: listen.into(),
            public_url: Some(public_url.into()),
            rate_limit: RateLimitConfig::default(),
            peers: HashMap::new(),
            peers_file: None,
            board_file: None,
            agent_file: None,
            staging_dir: None,
            outbound_receipts_file: None,
            peer_files: None,
            own_handoffs: Vec::new(),
            collect_every: relay::COLLECT_EVERY,
            tell_again: TELL_AGAIN,
            daemon_program: Arc::new(DaemonProgram::installed(agent_name)),
        }
    }
}

pub struct A2AHandler {
    identity: A2AIdentity,
    peers: Mutex<HashMap<String, PeerEndpoint>>,
    /// The peers file, and what it looked like when it was last read.
    peers_file: std::sync::OnceLock<std::path::PathBuf>,
    peers_read: Mutex<Option<(std::time::SystemTime, u64)>>,
    relay: Option<Arc<RelayClient>>,
    agent: ureq::Agent,
    shutdown: Arc<ShutdownSignal>,
    telemetry: Arc<dyn TelemetrySink>,
    paused: AtomicBool,
    receipts: Mutex<HashMap<(String, String), A2AReceiptState>>,
    receipts_file: Option<OffsetFile<SavedA2AReceipts>>,
    health: Arc<A2AHealth>,
    /// The address peers reach this sense at, once it serves it.
    public_url: std::sync::OnceLock<String>,
    board_file: std::sync::OnceLock<std::path::PathBuf>,
    agent_file: std::sync::OnceLock<PathBuf>,
    peer_files: std::sync::OnceLock<PeerFiles>,
    own_handoffs: std::sync::OnceLock<Vec<KeyHandoff>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum A2AReceiptState {
    Delivered(DeliveryReceipt),
    Sending,
}

type SavedA2AReceipts = Vec<((String, String), A2AReceiptState)>;

fn unconfirmed_a2a(detail: &str) -> RpcError {
    let mut err = RpcError::new(
        code::UNCONFIRMED,
        format!("{detail}. Do not resend; check with the peer first."),
    );
    err.data = Some(json!({"may_have_arrived": true}));
    err
}

impl A2AHandler {
    pub fn new(
        identity: A2AIdentity,
        peers: HashMap<String, PeerEndpoint>,
        relay: Option<Arc<RelayClient>>,
        shutdown: Arc<ShutdownSignal>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        let within = match relay {
            Some(_) => DIRECT_BEFORE_RELAY,
            None => Duration::from_secs(15),
        };
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(within.min(Duration::from_secs(10)))
            .timeout_read(within)
            .timeout(within)
            .redirects(0)
            .build();
        let health = Arc::new(A2AHealth::new());
        health.set_registered_peers(peers.len());
        Self {
            identity,
            peers: Mutex::new(peers),
            peers_file: std::sync::OnceLock::new(),
            peers_read: Mutex::new(None),
            relay,
            agent,
            shutdown,
            telemetry,
            paused: AtomicBool::new(false),
            receipts: Mutex::new(HashMap::new()),
            receipts_file: None,
            health,
            public_url: std::sync::OnceLock::new(),
            board_file: std::sync::OnceLock::new(),
            agent_file: std::sync::OnceLock::new(),
            peer_files: std::sync::OnceLock::new(),
            own_handoffs: std::sync::OnceLock::new(),
        }
    }

    /// Loads pending and confirmed sends before this handler can accept outbound work.
    pub fn open_outbound_receipts(&mut self, path: PathBuf) -> std::io::Result<()> {
        let file = OffsetFile::new(path);
        if let Some(saved) = file.load()? {
            lock(&self.receipts).extend(saved);
        }
        self.receipts_file = Some(file);
        Ok(())
    }

    fn save_receipts(
        &self,
        entries: &HashMap<(String, String), A2AReceiptState>,
    ) -> std::io::Result<()> {
        if let Some(file) = &self.receipts_file {
            let saved = entries
                .iter()
                .map(|(key, state)| (key.clone(), state.clone()))
                .collect();
            file.save(&saved)?;
        }
        Ok(())
    }

    fn begin_send(&self, p: &OutboundParams) -> Result<Option<DeliveryReceipt>, RpcError> {
        let key = (p.conversation_id.clone(), p.idempotency_key.clone());
        let mut entries = lock(&self.receipts);
        if let Some(state) = entries.get(&key) {
            return match state {
                A2AReceiptState::Delivered(receipt) => Ok(Some(receipt.clone())),
                A2AReceiptState::Sending => Err(unconfirmed_a2a(
                    "a previous A2A send may already have arrived",
                )),
            };
        }
        let mut next = entries.clone();
        next.insert(key, A2AReceiptState::Sending);
        self.save_receipts(&next).map_err(|e| {
            not_taken(
                code::RETRYABLE,
                format!(
                    "A2A receipt could not be saved, so nothing was sent; it is safe to retry ({e})"
                ),
            )
        })?;
        *entries = next;
        Ok(None)
    }

    fn clear_sending(&self, p: &OutboundParams) -> Result<(), RpcError> {
        let key = (p.conversation_id.clone(), p.idempotency_key.clone());
        let mut entries = lock(&self.receipts);
        let mut next = entries.clone();
        if matches!(next.get(&key), Some(A2AReceiptState::Sending)) {
            next.remove(&key);
            self.save_receipts(&next).map_err(|e| {
                unconfirmed_a2a(&format!(
                    "the unsent A2A receipt could not be cleared ({e})"
                ))
            })?;
            *entries = next;
        }
        Ok(())
    }

    /// The peers, as the file lists them now: an agent added while this runs is reached without
    /// a restart. A file that no longer loads leaves the peers as they were.
    fn peers(&self) -> std::sync::MutexGuard<'_, HashMap<String, PeerEndpoint>> {
        let mut peers = lock(&self.peers);
        let Some(file) = self.peers_file.get() else {
            return peers;
        };
        let looks = std::fs::metadata(file)
            .and_then(|m| Ok((m.modified()?, m.len())))
            .ok();
        let mut read = lock(&self.peers_read);
        if looks.is_none() || *read == looks {
            return peers;
        }
        *read = looks;
        match crate::peers::load_peers_file(file) {
            Ok(now) => {
                self.health.set_registered_peers(now.len());
                *peers = now;
            }
            Err(why) => self.telemetry.emit(
                event("peers_file_unreadable", Level::Warn)
                    .attr("detail", format!("{why}; the peers stay as they were")),
            ),
        }
        peers
    }

    /// The file the peers are listed in; set once at start.
    pub fn set_peers_file(&self, file: std::path::PathBuf) {
        let _ = self.peers_file.set(file);
    }

    /// The address peers reach this sense at; set once at start.
    pub fn set_public_url(&self, url: &str) {
        let _ = self.public_url.set(url.into());
    }

    /// Where the daemon leaves the board Family peers get; set once at start.
    pub fn set_board_file(&self, file: std::path::PathBuf) {
        let _ = self.board_file.set(file);
    }

    /// This agent's `agent.json`; set once at start.
    pub fn set_agent_file(&self, file: PathBuf) {
        let _ = self.agent_file.set(file);
    }

    /// Whether this agent's model is billed by use, as its own `agent.json` says now. Only these
    /// words reach a peer, whatever the file holds.
    pub(crate) fn model_billing(&self) -> &'static str {
        let agent = (self.agent_file.get())
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_default();
        match agent["senses"]["a2a"]["modelBilling"].as_str() {
            Some("by-use") => "by-use",
            Some("plan") => "plan",
            _ => "unknown",
        }
    }

    /// The files that say who a peer is; set once at start.
    pub fn set_peer_files(&self, files: PeerFiles) {
        let _ = self.peer_files.set(files);
    }

    /// The handoffs between this agent's own keys; set once at start.
    pub fn set_own_handoffs(&self, handoffs: Vec<KeyHandoff>) {
        let _ = self.own_handoffs.set(handoffs);
    }

    /// Follows the key change to `did` that its verified message, or a refusal, carried. `false`
    /// when it couldn't be saved, so the same handoffs are needed again.
    pub(crate) fn follow_key_change(&self, did: &str, carried: &Value) -> bool {
        let Some(files) = self.peer_files.get() else {
            return true;
        };
        let mut peers = self.peers();
        let followed = handoff::follow(files, did, carried);
        let saved = !matches!(followed, Err(NotFollowed::Unsaved(_)));
        match followed {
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
                    .attr("reason", why.to_string()),
            ),
        }
        saved
    }

    /// The DID that the agent `did` once was signs with now, when it changed its key.
    fn current_did(&self, did: &str) -> Option<String> {
        let files = self.peer_files.get().filter(|_| !self.knows(did))?;
        current_did(&files.bundle.join("friends"), did)
    }

    /// The DIDs the peer `did` signed with before, newest first.
    pub(crate) fn past_dids(&self, did: &str) -> Vec<String> {
        let files = self.peer_files.get();
        files.map_or_else(Vec::new, |f| past_dids(&f.bundle.join("friends"), did))
    }

    /// The handoffs between this agent's own keys, if it changed one.
    pub(crate) fn own_handoffs(&self) -> Option<&Vec<KeyHandoff>> {
        self.own_handoffs.get().filter(|h| !h.is_empty())
    }

    pub fn register_peer(&self, peer: PeerEndpoint) {
        let mut peers = self.peers();
        peers.insert(peer.peer_did.clone(), peer);
        self.health.set_registered_peers(peers.len());
    }

    /// Whether `did` is in the peers file.
    pub fn knows(&self, did: &str) -> bool {
        self.peers().contains_key(did)
    }

    /// Who the relay should take messages from: the peers, by the digests of their credentials.
    pub(crate) fn relay_senders(&self, relay: &RelayClient, files: bool) -> BTreeSet<String> {
        relay.digests(self.peers().keys(), files)
    }

    /// `did`'s name in the peers file, or its DID.
    fn name_of(&self, did: &str) -> String {
        let named = self.peers().get(did).and_then(|p| p.name.clone());
        named.unwrap_or_else(|| did.to_owned())
    }

    /// A message from `did` reached the daemon by `route`.
    pub(crate) fn record_inbound(&self, did: &str, route: &'static str) {
        self.health
            .record_inbound(now_ms(), &self.name_of(did), route);
    }

    /// The counters `GET /health` reports: this handler's sends and peer count.
    pub fn health(&self) -> &Arc<A2AHealth> {
        &self.health
    }

    // Older peers reject a large body before they can even read the caption. Only a
    // card for this DID can opt them out; a missing card proves nothing.
    fn peer_takes_files(&self, url: &str, did: &str) -> Option<bool> {
        let card = own_card_url(url)?;
        // #4015, 2026-12-27: a quarter of the existing direct budget for the
        // optional card lookup. An estimate; an unreachable card needn't block a send.
        let answer = self
            .agent
            .get(&card)
            .timeout(DIRECT_BEFORE_RELAY / 4)
            .call();
        let card: Value = serde_json::from_str(&answer.ok()?.into_string().ok()?).ok()?;
        (card["did"] == did).then(|| card["metadata"]["ouro"]["maxAttachmentBytes"].is_u64())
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
            let body = body.to_string();
            if body.len() > MAX_A2A_REQUEST_BYTES {
                return Direct::Refused {
                    code: code::TERMINAL,
                    reason: format!(
                        "the sealed message is {} bytes; the direct limit is 1 MiB. Send less text or smaller files",
                        body.len()
                    ),
                    whole_busy: false,
                    arrival: Arrival::No,
                    handoffs: Value::Null,
                };
            }
            let sent = self
                .agent
                .post(url)
                .set("Content-Type", "application/json")
                .send_string(&body);
            let (status, text) = match sent {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(ureq::Error::Status(status, r)) => {
                    (status, r.into_string().unwrap_or_default())
                }
                Err(ureq::Error::Transport(t)) => {
                    return Direct::NotReached {
                        detail: t.to_string(),
                        arrival: Arrival::cut_off(t.kind()),
                    };
                }
            };
            if status == 413 {
                // #4015, 2026-12-27: the previous MAX_A2A_REQUEST_BYTES and its
                // exact pre-parse response, not a gateway's generic size error.
                if body.len() > 128 * 1024
                    && serde_json::from_str::<Value>(&text)
                        .is_ok_and(|v| v == json!({"error":"payload_too_large"}))
                {
                    return Direct::LegacySizeRefusal;
                }
                return Direct::Refused {
                    code: code::TERMINAL,
                    reason: "HTTP 413: the receiver's size limit is below the 1 MiB default. Send a smaller message".into(),
                    whole_busy: false,
                    arrival: Arrival::No,
                    handoffs: Value::Null,
                };
            }
            match json_rpc_answer(status, &text, id) {
                Some(Direct::Refused {
                    code: METHOD_NOT_FOUND,
                    ..
                }) if method == "message/send" => {
                    method = "SendMessage";
                }
                // It took this message before: it remembers only what its host accepted. An agent
                // on the v1 engine also says "replayed" of what it refused, so that is a refusal.
                Some(Direct::Refused { reason, .. }) if reason == REPLAYED => {
                    return Direct::Accepted {
                        state: reason,
                        files: None,
                    };
                }
                Some(answer) => return answer,
                None => {
                    return Direct::NotReached {
                        detail: format!("HTTP {status} that is not a JSON-RPC answer"),
                        arrival: Arrival::after(status),
                    };
                }
            }
        }
    }

    fn settle(
        &self,
        p: &OutboundParams,
        route: &str,
        text_only: bool,
        now: u64,
    ) -> Result<DeliveryReceipt, RpcError> {
        let key = &p.idempotency_key;
        let prefix = if text_only {
            ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX
        } else {
            ""
        };
        let receipt = DeliveryReceipt {
            external_message_id: format!("{prefix}{route}:{key}"),
            delivered_at: now,
            other_message_ids: vec![],
        };
        let mut receipts = lock(&self.receipts);
        let mut next = receipts.clone();
        next.insert(
            (p.conversation_id.clone(), key.clone()),
            A2AReceiptState::Delivered(receipt.clone()),
        );
        self.save_receipts(&next)
            .map_err(|e| unconfirmed_a2a(&format!("the A2A result could not be saved ({e})")))?;
        *receipts = next;
        Ok(receipt)
    }
}

/// Why this machine can't stand in for a peer at `host` and `port`, which its resolver sends to
/// `at` (nothing: it can't resolve the name), or `None` when it can.
fn unchecked(host: &str, port: u16, at: &[std::net::IpAddr]) -> Option<String> {
    // The ports Funnel can listen on: https://tailscale.com/kb/1223/funnel, read 2026-12-29.
    const FUNNEL_PORTS: [u16; 3] = [443, 8443, 10000];
    // A machine whose own resolver can't see its public name: Tailscale in userspace networking
    // has no MagicDNS.
    if at.is_empty() {
        return Some(format!(
            "peers' view unchecked: this machine can't resolve {host}, so it can't fetch its own card the way a peer does"
        ));
    }
    // Tailscale's own ranges: 100.64.0.0/10 and fd7a:115c:a1e0::/48.
    let tailnet = |ip: &std::net::IpAddr| match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
        std::net::IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    };
    // Turning Funnel on for another service publishes the machine's name, so that machine then
    // finds Funnel's public address, which never answers on a port Funnel doesn't carry, while
    // peers on the tailnet still reach the sense.
    let public_only =
        host.ends_with(".ts.net") && !FUNNEL_PORTS.contains(&port) && !at.iter().any(tailnet);
    public_only.then(|| format!(
        "peers' view unchecked: this machine finds only a public address for {host}, and Tailscale Funnel doesn't carry port {port}, so it can't fetch its own card the way a peer on the tailnet does"
    ))
}

impl SenseHandler for A2AHandler {
    fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        match lock(&self.receipts).get(&(p.conversation_id, p.idempotency_key)) {
            Some(A2AReceiptState::Delivered(receipt)) => Ok(receipt.clone()),
            Some(A2AReceiptState::Sending) | None => Err(unconfirmed_a2a(
                "No saved peer acknowledgment for this send; it may have arrived",
            )),
        }
    }

    /// Fetches this sense's own agent card from its public address, the way a peer does, and
    /// checks it names this sense's `did`. Without a working address, checks the relay instead.
    fn probe(&self) -> Result<String, RpcError> {
        let by_relay = |no_address: String| {
            let relay = self.relay.as_ref()?;
            Some(match relay.waiting() {
                Ok(_) => Ok(format!(
                    "{no_address}, so peers' messages come through the relay at {}, which answers",
                    relay.url()
                )),
                Err(e) => Err(RpcError::new(
                    code::RETRYABLE,
                    format!(
                        "{no_address}, and the relay at {} doesn't work: {}",
                        relay.url(),
                        e.why
                    ),
                )),
            })
        };
        let Some(public) = self.public_url.get() else {
            return by_relay("this sense has no address of its own".into())
                .unwrap_or_else(|| Err(RpcError::new(code::UNSUPPORTED, "not serving yet")));
        };
        let url = url::Url::parse(public).map_err(|e| {
            RpcError::new(code::TERMINAL, format!("bad public URL `{public}`: {e}"))
        })?;
        // This machine may not see its public address the way a peer does; say so, not that it fails.
        let host = url.host_str().unwrap_or_default();
        let port = url.port_or_known_default().unwrap_or(443);
        let at: Vec<std::net::IpAddr> = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
            .map(|found| found.map(|a| a.ip()).collect())
            .unwrap_or_default();
        if let Some(why) = unchecked(host, port, &at) {
            return Ok(why);
        }
        let did = match crate::server::discover_peer_card(&self.agent, &url) {
            Ok((did, _)) => did,
            Err(e) => {
                let why = format!("peers can't reach this sense: {e}");
                return by_relay(format!("peers can't reach {public} ({e})"))
                    .unwrap_or_else(|| Err(RpcError::new(code::RETRYABLE, why)));
            }
        };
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
        if let Some(r) = lock(&self.receipts)
            .get(&(p.conversation_id.clone(), p.idempotency_key.clone()))
            .cloned()
        {
            return match r {
                A2AReceiptState::Delivered(receipt) => Ok(receipt),
                A2AReceiptState::Sending => Err(unconfirmed_a2a(
                    "a previous A2A send may already have arrived",
                )),
            };
        }
        if p.waits_for_resume() && self.paused.load(Ordering::SeqCst) {
            let mut paused = RpcError::paused("a2a sense is paused");
            paused.data = Some(json!({"reason": "paused", "may_have_arrived": false}));
            return Err(paused);
        }
        let asked = &p.conversation_id;
        let to = self.current_did(asked).unwrap_or_else(|| asked.clone());
        // A sender with no peers-file entry (a watchdog that only notifies) left no way back, so
        // it expects no answer: the turn's answer and the host's notices (`out:`, `notice:`) are
        // set down here, never tried and never reported lost. A deliberate send still fails.
        let answer =
            p.idempotency_key.starts_with("out:") || p.idempotency_key.starts_with("notice:");
        let skip = match p.kind {
            _ if answer && !self.peers().contains_key(&to) => "no-reply",
            OutboundKind::Message | OutboundKind::StreamFinal => "",
            _ => "stream-skip",
        };
        if !skip.is_empty() {
            return self.settle(&p, &format!("a2a-{skip}"), false, now_ms());
        }
        if let Some(receipt) = self.begin_send(&p)? {
            return Ok(receipt);
        }
        let delivered = self.deliver(&p, &to, true);
        if let Err(error) = &delivered
            && error.code != code::UNCONFIRMED
        {
            self.clear_sending(&p)?;
        }
        match &delivered {
            Ok(_) => self.health.record_send_ok(now_ms()),
            // The peer answered that it can't take a message now. This sense is fine.
            Err(e)
                if e.code == code::RETRYABLE
                    && e.data.as_ref().is_some_and(|d| d["verdict"] == "refused") => {}
            Err(_) => self.health.record_send_failure(now_ms()),
        }
        delivered
    }

    fn a2a_sent_status(&self, p: OutboundParams) -> Result<Option<A2aMessageStatus>, RpcError> {
        let address = self.current_did(&p.conversation_id);
        let peer = self
            .peers()
            .get(address.as_deref().unwrap_or(&p.conversation_id))
            .cloned();
        let Some(peer) = peer else {
            return Err(RpcError::new(
                code::RETRYABLE,
                "The receiver is no longer in the peer directory. Check its address with `ouro a2a` before looking up status again.",
            ));
        };
        let Some(url) = peer.direct_url else {
            return Err(RpcError::new(
                code::RETRYABLE,
                "The receiver has no direct address for a live status read. The relay cannot report receiver progress. Check again once the peer has a direct address.",
            ));
        };
        crate::status::lookup(
            &self.agent,
            &url,
            &peer.peer_did,
            &self.identity,
            &self.binding_id(&p),
        )
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

impl A2AHandler {
    /// Tells every peer of this agent's key changes, until each has answered. Runs at every start,
    /// so nobody has to remember who has heard. It carries no text, so no turn starts at the peer.
    /// An older version refuses that without reading on, so a refusal is no answer.
    fn tell_peers(&self, mut wait: Duration) {
        let mut untold: Vec<String> = self.peers().keys().cloned().collect();
        loop {
            untold.retain(|did| {
                if self.paused.load(Ordering::SeqCst) || self.shutdown.wait(Duration::ZERO) {
                    return true;
                }
                let to = self.current_did(did).unwrap_or_else(|| did.clone());
                // Random, because the relay could guess the rest of what the id is made from.
                let told = random_id().is_ok_and(|key| {
                    let news = OutboundParams {
                        meta: HostMeta {
                            nonce: String::new(),
                            seq: 0,
                        },
                        idempotency_key: key,
                        transport: TRANSPORT.into(),
                        conversation_id: to.clone(),
                        thread_id: None,
                        in_reply_to: None,
                        kind: OutboundKind::Message,
                        stream_id: None,
                        text: String::new(),
                        composed_ui: None,
                        attachments: vec![],
                        asked_by: None,
                    };
                    self.deliver(&news, &to, true).is_ok()
                });
                !told
            });
            if untold.is_empty() || self.shutdown.wait(wait) {
                return;
            }
            wait = (wait * 2).min(TELL_AGAIN_AT_MOST);
        }
    }

    /// Seals a message for the peer `to` and delivers it directly, else through the relay. When
    /// the peer refuses it as one whose key has changed since, follows the change and, `once`,
    /// sends it to the new key.
    fn binding_id(&self, p: &OutboundParams) -> String {
        let first = self.own_handoffs().and_then(|h| h.first());
        message_id(
            first.map_or(&self.identity.did, |h| &h.old_did),
            &p.conversation_id,
            &p.idempotency_key,
            &p.text,
        )
    }

    fn deliver(
        &self,
        p: &OutboundParams,
        to: &str,
        once: bool,
    ) -> Result<DeliveryReceipt, RpcError> {
        let peer = self.peers().get(to).cloned().ok_or_else(|| {
            let file = "the peers file (ouro a2a onboard does it from the agent's card)";
            let why = format!("A2A peer `{to}` is unknown here: add it to {file}");
            not_taken(code::TERMINAL, why)
        })?;
        let ed_pub = decode_did_key(&peer.peer_did)
            .ok_or_else(|| not_taken(code::TERMINAL, "peer DID is not a valid Ed25519 did:key"))?;
        let x_pub = x25519_public_from_ed25519(&ed_pub)
            .ok_or_else(|| not_taken(code::TERMINAL, "cannot derive peer X25519 key"))?;
        let now = now_ms();
        let mut plain = message_envelope(&self.identity.did, &p.text, now);
        plain[MODEL_BILLING_FIELD] = json!(self.model_billing());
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
        let board = board.and_then(|file| crate::peers::board_for(file, &peer.peer_did));
        // Whose ask it passes on. Only a Family peer hears who and where; the rest hear how far
        // that person is trusted.
        let asked = p.asked_by.clone().map(AskedBy::sendable);
        let asked = asked.map(|asked| match &board {
            Some(_) => asked,
            None => AskedBy {
                trust: asked.trust,
                who: asked.who,
                ..AskedBy::default()
            },
        });
        if let (Some(board), Some(fields)) = (board, plain.as_object_mut()) {
            fields.insert("board".into(), board);
        }
        if let (Some(asked), Some(fields)) = (asked, plain.as_object_mut()) {
            fields.insert("askedBy".into(), json!(asked));
        }
        if let (Some(handoffs), Some(fields)) = (self.own_handoffs(), plain.as_object_mut()) {
            fields.insert(KEY_HANDOFFS_FIELD.into(), json!(handoffs));
        }
        // The same for each try, whichever of the two agents changed its key in between: named by
        // this agent's first key and by the address the message was given.
        let id = self.binding_id(p);
        let seal = |body: &Value| {
            seal_envelope_as(
                body,
                FriendsKind::Message,
                &self.identity,
                &peer.peer_did,
                &x_pub,
                &id,
            )
            .map_err(|e| not_taken(code::INTERNAL_ERROR, e))
        };
        let files = !p.attachments.is_empty();
        if files {
            plain["attachments"] = attachments::encode(&p.attachments)?;
        }
        let sealed = seal(&plain)?;
        if let Some(fields) = plain.as_object_mut() {
            fields.remove("attachments");
        }
        let caption = || {
            if p.text.trim().is_empty() {
                return Err(RpcError::new(
                    code::TERMINAL,
                    "This peer doesn't take files. Nothing was sent. Update the receiving agent or send text alone.",
                ));
            }
            seal(&plain)
        };

        let did = peer.peer_did.as_str();
        let key = &p.idempotency_key;

        let mut unreached = None;
        let mut text_only = false;
        if let Some(url) = &peer.direct_url {
            let support = files.then(|| self.peer_takes_files(url, did)).flatten();
            text_only = support == Some(false);
            let text = text_only.then(caption).transpose()?;
            let mut answer = self.post_direct(url, did, key, text.as_ref().unwrap_or(&sealed));
            if matches!(answer, Direct::LegacySizeRefusal) && files && support.is_none() {
                text_only = true;
                answer = self.post_direct(url, did, key, &caption()?);
            }
            match answer {
                Direct::LegacySizeRefusal => {
                    return Err(not_taken(
                        code::TERMINAL,
                        "The peer refused the sealed message (HTTP 413). Older peers take up to 128 KiB. Send a smaller message.",
                    ));
                }
                Direct::Accepted {
                    state,
                    files: accepted,
                } => {
                    if files && !text_only && accepted != Some(p.attachments.len() as u64) {
                        if state == REPLAYED || p.text.trim().is_empty() {
                            return Err(RpcError::new(
                                code::UNCONFIRMED,
                                "The peer took the message but did not confirm the files. Check with the peer before resending.",
                            ));
                        }
                        text_only = true;
                    }
                    self.health.record_route(&self.name_of(did), "direct");
                    self.telemetry.emit(
                        event("a2a_delivered", Level::Info)
                            .attr("rung", "direct")
                            .attr("state", state.as_str()),
                    );
                    return self.settle(p, "direct", text_only, now);
                }
                Direct::Refused {
                    code: peer_code,
                    reason,
                    handoffs,
                    whole_busy,
                    arrival,
                } => {
                    let newest = handoffs
                        .as_array()
                        .and_then(|h| h.last()?["newDid"].as_str());
                    if let Some(newest) = newest.filter(|_| once) {
                        self.follow_key_change(newest, &handoffs);
                        // Only what this peer's own old key signed leads on from its DID.
                        if let Some(now) = self.current_did(did) {
                            return self.deliver(p, &now, false);
                        }
                    }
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
                            if arrival.possible() {
                                format!(
                                    "peer `{did}` at {url} may have taken the message: {reason}"
                                )
                            } else {
                                format!(
                                    "peer `{did}` at {url} is busy and did not take the message: {reason}"
                                )
                            },
                        )
                    } else {
                        RpcError::new(
                            code::TERMINAL,
                            format!("peer `{did}` at {url} refused the message: {reason}"),
                        )
                    };
                    let mut data = json!({"verdict": "refused", "peer_code": peer_code});
                    if whole_busy {
                        data["whole_message"] = json!(true);
                    } else {
                        arrival.record(&mut data);
                    }
                    err.data = Some(data);
                    return Err(err);
                }
                Direct::NotReached { detail, arrival } => unreached = Some((detail, arrival)),
            }
        }
        let (detail, direct) = unreached.unwrap_or_else(|| ("it has no url".into(), Arrival::No));
        if direct.possible() {
            let mut error = unconfirmed_a2a(&format!(
                "peer `{did}` did not confirm delivery ({detail}); it may have been delivered"
            ));
            error.data = Some(json!({"verdict": "unreached", "may_have_arrived": true}));
            return Err(error);
        }
        let unsent = |code, why: String, arrival: Arrival| {
            let may_have_arrived = arrival.possible();
            let fate = if may_have_arrived {
                "it may have been delivered"
            } else {
                "it was not delivered"
            };
            let mut err = RpcError::new(
                if may_have_arrived {
                    code::UNCONFIRMED
                } else {
                    code
                },
                format!(
                    "peer `{did}` not reachable directly ({detail}){why}; {fate}{}",
                    if may_have_arrived {
                        ". Do not resend; check with the peer first."
                    } else {
                        ""
                    }
                ),
            );
            let mut data = json!({"verdict": "unreached"});
            arrival.record(&mut data);
            err.data = Some(data);
            err
        };
        let Some(relay) = &self.relay else {
            let why = ", and this sense uses no relay".into();
            return Err(unsent(code::RETRYABLE, why, Arrival::No));
        };
        // Keep the same binding id on both routes: if the direct copy arrived, the
        // peer drops the repeat. Only an explicit rejection permits a text-only retry.
        let queued = if text_only {
            relay.send(did, &id, &caption()?)
        } else {
            match relay.enqueue(did, &id, &sealed, files) {
                Err(e) if files && e.status == Some(403) => {
                    text_only = true;
                    relay.send(did, &id, &caption()?)
                }
                result => result,
            }
        };
        if let Err(e) = queued {
            // Only a peer with no address of its own has nothing better to wait for.
            let turned_away = matches!(e.status, Some(400..=428 | 430..=499));
            let code = if e.status == Some(413) || (turned_away && peer.direct_url.is_none()) {
                code::TERMINAL
            } else {
                code::RETRYABLE
            };
            let why = format!(" or through the relay at {} ({})", relay.url(), e.why);
            return Err(unsent(code, why, e.arrival));
        }
        self.health.record_route(&self.name_of(did), "relay");
        self.telemetry.emit(
            event("a2a_delivered", Level::Info)
                .attr("rung", "relay")
                .attr("direct_may_have_arrived", direct.possible()),
        );
        self.settle(p, "relay", text_only, now)
    }
}

/// Says at startup who can be messaged, so a missing peer directory shows up before the
/// first reply fails.
fn report_peers(
    peers: &HashMap<String, PeerEndpoint>,
    relay: Option<&str>,
    telemetry: &dyn TelemetrySink,
) {
    let direct = peers.values().filter(|p| p.direct_url.is_some()).count();
    telemetry.emit(
        event("peers_loaded", Level::Info)
            .attr("count", peers.len())
            .attr("direct", direct)
            .attr("relay", relay),
    );
    if peers.is_empty() {
        telemetry.emit(event("no_peers", Level::Warn).attr(
            "detail",
            "no peers are configured, so replies to other agents cannot be sent; add one \
             with `ouro a2a onboard`",
        ));
    }
}

pub struct A2ASense {
    client: Arc<SenseClient>,
    handler: Arc<A2AHandler>,
    server: Option<A2AHttpServer>,
    /// Reads the relay, when there is one.
    collector: Option<JoinHandle<()>>,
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
        let url = relay.as_ref().map(|r| r.url());
        report_peers(&cfg.peers, url, telemetry.as_ref());
        let shutdown = Arc::new(ShutdownSignal::default());
        let mut handler = A2AHandler::new(
            identity.clone(),
            cfg.peers.clone(),
            relay.clone(),
            Arc::clone(&shutdown),
            Arc::clone(&telemetry),
        );
        if let Some(file) = cfg.outbound_receipts_file {
            handler.open_outbound_receipts(file)?;
        }
        let handler = Arc::new(handler);
        if let Some(url) = &cfg.public_url {
            handler.set_public_url(url);
        }
        if let Some(file) = cfg.peers_file {
            handler.set_peers_file(file);
        }
        if let Some(file) = cfg.board_file {
            handler.set_board_file(file);
        }
        if let Some(file) = cfg.agent_file {
            handler.set_agent_file(file);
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
        let intake = Arc::new(Intake {
            identity: identity.clone(),
            seen,
            client: Arc::clone(&client),
            telemetry,
            handler: Arc::clone(&handler),
            staging_dir: cfg.staging_dir,
        });
        let server = A2AHttpServer::start(ServerStartParams {
            listen: cfg.listen,
            agent_name: cfg.agent_name,
            public_url: cfg.public_url,
            rate_limit: cfg.rate_limit,
            daemon_program: cfg.daemon_program,
            intake: Arc::clone(&intake),
        })?;
        if handler.own_handoffs().is_some() {
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || handler.tell_peers(cfg.tell_again));
        }
        let collector = relay.map(|relay| {
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                relay::collect(&relay, &intake, &shutdown, cfg.collect_every)
            })
        });
        Ok(Self {
            client,
            handler,
            server: Some(server),
            collector,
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
        if let Some(t) = self.collector.take() {
            let _ = t.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unchecked;

    #[test]
    fn a_peers_view_is_unchecked_only_where_this_machine_cant_have_it() {
        let at = |ips: &[&str]| -> Vec<std::net::IpAddr> {
            ips.iter().map(|ip| ip.parse().unwrap()).collect()
        };
        let public = at(&["203.0.113.7", "2001:db8::7"]);
        let host = "studio.tail-net.ts.net";
        assert!(
            unchecked(host, 18921, &[])
                .unwrap()
                .contains("can't resolve")
        );
        let funnel = unchecked(host, 18921, &public).unwrap();
        assert!(
            funnel.contains("Funnel doesn't carry port 18921"),
            "{funnel}"
        );
        assert!(unchecked(host, 18921, &at(&["100.128.0.1"])).is_some());
        // Funnel can carry these, so an address that doesn't answer there is a real failure.
        for port in [443, 8443, 10000] {
            assert_eq!(unchecked(host, port, &public), None, "{port}");
        }
        for tailnet in [
            "100.64.0.0",
            "100.127.255.255",
            "::ffff:100.74.1.2",
            "fd7a:115c:a1e0::1",
        ] {
            assert_eq!(unchecked(host, 18921, &at(&["203.0.113.7", tailnet])), None);
        }
        assert_eq!(unchecked("agent.example.test", 18921, &public), None);
    }
}
