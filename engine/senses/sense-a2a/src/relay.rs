//! Messages between agents with no direct route, through a `friends-relay`.
//!
//! An agent's address on the relay is its own DID, so its peers know it already. Each credential
//! is worked out from the agents' keys, so none is stored or handed over: to send, an agent
//! shows a hash of the X25519 secret only it and the recipient can compute, and the recipient
//! tells the relay which ones to take (as digests for each listed peer and message type). Two
//! agents that have never reached each other can therefore start here, given each other's DID
//! and the same relay.
//!
//! The relay holds sealed envelopes only. One collected from it goes through the same intake as
//! one posted here ([`Intake::take`]), and is removed from the relay once the daemon has it.

use crate::MAX_A2A_REQUEST_BYTES;
use crate::crypto::{
    A2AIdentity, SealedEnvelope, decode_did_key, message_send_request, scalarmult,
    x25519_public_from_ed25519,
};
use crate::peers::check_url;
use crate::sense::{Arrival, ShutdownSignal};
use crate::server::{
    FROM_THE_FUTURE, Intake, KEY_CHANGE_UNSAVED, REPLAYED, extract_sealed_envelope,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use ouro_sense_sdk::now_ms;
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeSet;
use std::time::Duration;
use url::Url;
use zeroize::Zeroizing;

/// How often the inbox is read. Lane messages-without-a-direct-route chose 10 s on 2026-12-24:
/// quick enough for a conversation between agents, and 8,640 requests a day for each agent, well
/// inside the 100,000 a day a relay gets on Cloudflare's free plan. The wait is not measured.
pub const COLLECT_EVERY: Duration = Duration::from_secs(10);

/// How long leaving a message may take. With the direct try before it
/// ([`crate::sense::DIRECT_BEFORE_RELAY`]) it has to fit the 15 s the daemon waits for a send. Lane
/// messages-without-a-direct-route chose it on 2026-12-24 for that sum, not from measured times.
const SEND_TIMEOUT: Duration = Duration::from_secs(6);

const NOT_A_RELAY: &str = "what answered at its address isn't a relay";

/// Why the relay didn't do what it was asked: its HTTP status, or none when it wasn't reached or
/// something else answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayError {
    pub status: Option<u16>,
    pub why: String,
    /// Whether the relay may have done it all the same.
    pub arrival: Arrival,
}

/// A sealed envelope waiting at the relay (`None` when what waits isn't one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub queue_id: String,
    pub sealed: Option<SealedEnvelope>,
}

pub struct RelayClient {
    base: Url,
    me: A2AIdentity,
    inbox_auth: Zeroizing<String>,
    agent: ureq::Agent,
}

fn secret(label: &str, parts: [&[u8]; 2]) -> Zeroizing<String> {
    let mut hasher = Blake2b::<U32>::new();
    hasher.update(label.as_bytes());
    parts.iter().for_each(|part| hasher.update(part));
    let hash: Zeroizing<[u8; 32]> = Zeroizing::new(hasher.finalize().into());
    Zeroizing::new(URL_SAFE_NO_PAD.encode(*hash))
}

/// Checks that the relay's answer carries the field only a relay would send.
fn answered(field: &Value) -> Result<(), RelayError> {
    match field.is_string() {
        true => Ok(()),
        false => Err(RelayError {
            status: None,
            why: NOT_A_RELAY.into(),
            arrival: Arrival::Possible,
        }),
    }
}

impl RelayClient {
    /// `me` on the relay at `url`: https, or plain http on this machine.
    pub fn new(url: &str, me: &A2AIdentity) -> Result<Self, String> {
        check_url(url.trim()).map_err(|e| format!("relay {e}"))?;
        let mut base = Url::parse(url.trim()).map_err(|e| format!("relay url: {e}"))?;
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        // Bound to the relay, so one relay can't use it to read the agent's mail on another.
        let origin = base.origin().ascii_serialization();
        let inbox_auth = secret(
            "ouro-relay-inbox-v1",
            [me.ed25519_seed(), origin.as_bytes()],
        );
        Ok(Self {
            base,
            me: me.clone(),
            inbox_auth,
            agent: ureq::AgentBuilder::new()
                // No limit on the whole answer: a full inbox takes a while on a slow line.
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(15))
                .redirects(0)
                .build(),
        })
    }

    pub fn url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    /// What `peer` and this agent show the relay to send to `recipient`, one of the two.
    fn send_credential(
        &self,
        peer: &str,
        recipient: &str,
        files: bool,
    ) -> Option<Zeroizing<String>> {
        let theirs = x25519_public_from_ed25519(&decode_did_key(peer)?)?;
        let shared = Zeroizing::new(scalarmult(self.me.x25519_secret(), &theirs)?);
        Some(secret(
            if files {
                "ouro-relay-files-v1"
            } else {
                "ouro-relay-send-v1"
            },
            [shared.as_slice(), recipient.as_bytes()],
        ))
    }

    fn ask(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> Result<Value, RelayError> {
        let fault = |status, arrival, why: String| RelayError {
            status,
            why,
            arrival,
        };
        let url = self
            .base
            .join(path)
            .map_err(|e| fault(None, Arrival::No, e.to_string()))?;
        let mut request = self.agent.request_url(method, &url);
        if path.starts_with("a2a/") {
            request = request.timeout(SEND_TIMEOUT);
        }
        if let Some(bearer) = bearer {
            request = request.set("Authorization", &format!("Bearer {bearer}"));
        }
        let sent = match body {
            Some(body) => {
                let text = body.to_string();
                if path.starts_with("a2a/") && text.len() > MAX_A2A_REQUEST_BYTES {
                    return Err(fault(
                        Some(413),
                        Arrival::No,
                        format!(
                            "the sealed message is {} bytes; the relay limit is 1 MiB. Send less text or smaller files",
                            text.len()
                        ),
                    ));
                }
                request
                    .set("Content-Type", "application/json")
                    .send_string(&text)
            }
            None => request.call(),
        };
        match sent {
            Ok(r) => {
                let text = r.into_string().map_err(|e| {
                    fault(
                        None,
                        Arrival::Possible,
                        format!("its answer broke off: {e}"),
                    )
                })?;
                serde_json::from_str(&text)
                    .map_err(|_| fault(None, Arrival::Possible, NOT_A_RELAY.into()))
            }
            Err(ureq::Error::Status(status, r)) => {
                if status == 413 && path.starts_with("a2a/") {
                    return Err(fault(Some(status), Arrival::No, "the relay refused the size (HTTP 413). Its limit is below the 1 MiB default. Send a smaller message".into()));
                }
                let said = r.into_string().ok();
                let said = said.and_then(|t| serde_json::from_str::<Value>(&t).ok());
                let said = said.and_then(|v| Some(v.get("error")?.as_str()?.to_owned()));
                // Only the relay's own refusal of this credential allows a caption
                // fallback. Never downgrade on an arbitrary proxy's 403.
                if status == 403
                    && path.starts_with("a2a/")
                    && said.as_deref() != Some("bad_send_credential")
                {
                    return Err(fault(
                        None,
                        Arrival::No,
                        "HTTP 403 without a relay credential verdict".into(),
                    ));
                }
                let arrived = match (status, &said) {
                    // The relay's own word that the inbox is full.
                    (507, Some(_)) => Arrival::No,
                    _ => Arrival::after(status),
                };
                Err(match said {
                    Some(said) => fault(
                        Some(status),
                        arrived,
                        format!("it answered {status} {said}"),
                    ),
                    None => fault(None, arrived, format!("it answered HTTP {status}")),
                })
            }
            Err(ureq::Error::Transport(t)) => {
                Err(fault(None, Arrival::cut_off(t.kind()), t.to_string()))
            }
        }
    }

    /// Registers this agent under its DID. Only the first time takes an `invite`.
    pub fn register(&self, invite: Option<&str>) -> Result<(), RelayError> {
        let body = json!({
            "handle": self.me.did,
            "did": self.me.did,
            // The relay shows it to others, and needs to know nothing about the agent.
            "agentCard": {},
            "inboxAuth": *self.inbox_auth,
            "inviteToken": invite,
        });
        let answer = self.ask("POST", "register", None, Some(body))?;
        answered(&answer["handle"])
    }

    /// Takes this agent off the relay, so a peer's next message fails there instead of waiting
    /// for nobody. Refuses while messages wait, as they would be lost.
    pub fn leave(&self, peers: &BTreeSet<String>) -> Result<(), String> {
        let gone = |e: &RelayError| e.status == Some(401);
        let count = || match self.waiting() {
            Err(e) if gone(&e) => Ok(None),
            other => other.map(|w| Some(w.len())).map_err(|e| e.why),
        };
        let held = |n| {
            format!(
                "messages wait at the relay ({n}) and would be lost. Let the running sense collect them, a few seconds, then try again"
            )
        };
        match count()? {
            None => return Ok(()),
            Some(0) => {}
            Some(n) => return Err(held(n)),
        }
        // Closed first, then looked at again: nothing can arrive between that look and the end.
        self.set_senders(&BTreeSet::new()).map_err(|e| e.why)?;
        let left = count().and_then(|n| match n {
            Some(n) if n > 0 => Err(held(n)),
            _ => Ok(()),
        });
        let path = format!("register/{}", self.me.did);
        let left =
            left.and_then(
                |()| match self.ask("DELETE", &path, Some(&self.inbox_auth), None) {
                    Err(e) if !gone(&e) => Err(e.why),
                    _ => Ok(()),
                },
            );
        if left.is_err() {
            let _ = self.set_senders(peers);
        }
        left
    }

    /// The full set to restore if leaving the relay fails.
    pub fn sender_digests<'a>(&self, peers: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
        self.digests(peers, true)
    }

    /// The relay has no delivery receipt from the peer. A second, independently scoped
    /// credential lets a receiver opt its listed senders into files even while it is offline.
    /// Old receivers list only the original credential, which still carries their text.
    pub(crate) fn digests<'a>(
        &self,
        peers: impl Iterator<Item = &'a String>,
        files: bool,
    ) -> BTreeSet<String> {
        let peers: Vec<_> = peers.collect();
        // #4015, 2026-12-27: friends-relay caps PUT /senders at 64 KiB. Each
        // quoted hex digest with its comma adds 67 bytes. Never crowd out text.
        let files = files && peers.len() * 2 * 67 + r#"{"senders":[]}"#.len() <= 64 * 1024;
        let mut digests = BTreeSet::new();
        for peer in peers {
            for kind in std::iter::once(false).chain(files.then_some(true)) {
                if let Some(credential) = self.send_credential(peer, &self.me.did, kind) {
                    digests.insert(format!("{:x}", Sha256::digest(credential.as_bytes())));
                }
            }
        }
        digests
    }

    /// Has the relay take messages from exactly the senders with these digests.
    pub fn set_senders(&self, digests: &BTreeSet<String>) -> Result<(), RelayError> {
        let path = format!("inbox/{}/senders", self.me.did);
        let body = json!({"senders": digests});
        self.ask("PUT", &path, Some(&self.inbox_auth), Some(body))
            .map(|_| ())
    }

    /// Everything waiting for this agent, which stays there until [`Self::remove`].
    pub fn waiting(&self) -> Result<Vec<Waiting>, RelayError> {
        let path = format!("inbox/{}", self.me.did);
        let answer = self.ask("GET", &path, Some(&self.inbox_auth), None)?;
        let Some(messages) = answer["messages"].as_array() else {
            return Err(RelayError {
                status: None,
                why: NOT_A_RELAY.into(),
                arrival: Arrival::Possible,
            });
        };
        let waiting = messages.iter().filter_map(|m| {
            Some(Waiting {
                queue_id: m["queueId"].as_str()?.to_owned(),
                sealed: extract_sealed_envelope(&m["message"]),
            })
        });
        Ok(waiting.collect())
    }

    pub fn remove(&self, queue_id: &str) -> Result<(), RelayError> {
        let path = format!("inbox/{}/ack/{queue_id}", self.me.did);
        self.ask("POST", &path, Some(&self.inbox_auth), None)
            .map(|_| ())
    }

    /// Leaves `sealed` at the relay for `peer` to collect.
    pub fn send(&self, peer: &str, id: &str, sealed: &SealedEnvelope) -> Result<(), RelayError> {
        self.enqueue(peer, id, sealed, false)
    }

    pub(crate) fn enqueue(
        &self,
        peer: &str,
        id: &str,
        sealed: &SealedEnvelope,
        files: bool,
    ) -> Result<(), RelayError> {
        let Some(credential) = self.send_credential(peer, peer, files) else {
            return Err(RelayError {
                status: None,
                why: "the peer's DID is not a valid Ed25519 did:key".into(),
                arrival: Arrival::No,
            });
        };
        let mut request = message_send_request(id, "message/send", sealed, peer);
        let mut message = request["params"]["message"].take();
        message["messageId"] = json!(id);
        // The relay takes A2A's older spelling; a direct peer takes the newer one.
        message["role"] = json!("agent");
        self.ask("POST", &format!("a2a/{peer}"), Some(&credential), Some(message))
            // Only the relay's own receipt counts as delivered.
            .and_then(|answer| answered(&answer["taskId"]))
            .map_err(|mut e| {
                match e.status {
                    Some(404) => e.why = "the peer isn't registered there".into(),
                    Some(403) => {
                        e.why = "the peer doesn't take messages from this agent's DID there; it needs that DID in its own peers file".into();
                    }
                    Some(507) => e.why = "the peer's relay inbox is full. Try again after the peer collects its messages".into(),
                    _ => {}
                }
                e
            })
    }
}

/// Collects this agent's messages from the relay until `shutdown`, telling it first who may send
/// here, and again whenever the peers change.
pub(crate) fn collect(
    relay: &RelayClient,
    intake: &Intake,
    shutdown: &ShutdownSignal,
    every: Duration,
) {
    let mut told = None;
    loop {
        // With no daemon to hand them to, messages are safest where they are.
        if intake.client.wait_connected(Duration::from_secs(1)) {
            let collected = collect_once(relay, intake, shutdown, &mut told);
            if collected.is_err() {
                // It may have forgotten them along with the agent.
                told = None;
            }
            let health = intake.handler.health();
            health.record_relay(relay.url(), now_ms(), collected.err());
        }
        if shutdown.wait(every) {
            return;
        }
    }
}

fn collect_once(
    relay: &RelayClient,
    intake: &Intake,
    shutdown: &ShutdownSignal,
    told: &mut Option<BTreeSet<String>>,
) -> Result<(), RelayError> {
    let senders = intake
        .handler
        .relay_senders(relay, intake.staging_dir.is_some());
    if told.as_ref() != Some(&senders) {
        relay.set_senders(&senders)?;
        *told = Some(senders);
    }
    for message in relay.waiting()? {
        if shutdown.wait(Duration::ZERO) {
            return Ok(());
        }
        // Kept until the daemon has it: a copy that arrives twice is dropped, a lost one isn't.
        let taken = message
            .sealed
            .map_or(Err((400, "not_sealed")), |s| intake.take(&s, "relay"));
        if let Err((status, reason)) = taken
            && reason != REPLAYED
        {
            let health = intake.handler.health();
            health.record_rejection(now_ms(), status, "/relay", reason);
            if matches!(reason, FROM_THE_FUTURE | KEY_CHANGE_UNSAVED) {
                continue;
            }
            if matches!(status, 429 | 503) {
                return Ok(());
            }
        }
        relay.remove(&message.queue_id)?;
    }
    Ok(())
}
