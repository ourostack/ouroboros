use crate::media::MediaPolicy;
use crate::outage_replay::OutageReplayPolicy;
use ouro_arc::BackoffPolicy;
use ouro_core::exec::Trust;
use ouro_core::redact::SecretRedactor;
use ouro_sense_sdk::Limits;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// A transport a plugin may speak for, with the host-set ceiling on anyone arriving through it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportBinding {
    pub transport: String,
    pub trust_ceiling: Trust,
}

/// One authorized plugin. Only the SHA-256 of its bearer token is held here; the token itself
/// lives in the agent vault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenseBinding {
    pub sense_id: String,
    pub token_sha256: String,
    pub transports: Vec<TransportBinding>,
    /// The host's own knowledge that this plugin deduplicates outbound frames on their
    /// idempotency key (so a crashed send may be retried with the same key).
    #[serde(default)]
    pub idempotent_outbound: bool,
    /// The host's own knowledge that this plugin still knows after a restart which parts of a
    /// message it sent, so one that a dropped connection cut off may be asked for again.
    #[serde(default)]
    pub remembers_sends: bool,
}

impl SenseBinding {
    pub fn new(
        sense_id: &str,
        token: &str,
        transports: Vec<TransportBinding>,
        idempotent_outbound: bool,
    ) -> Self {
        Self {
            sense_id: sense_id.into(),
            token_sha256: token_digest(token),
            transports,
            idempotent_outbound,
            remembers_sends: false,
        }
    }

    pub fn ceiling_for(&self, transport: &str) -> Option<Trust> {
        self.transports
            .iter()
            .find(|t| t.transport == transport)
            .map(|t| t.trust_ceiling)
    }
}

pub fn token_digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub agent_id: String,
    pub lane: String,
    pub model: String,
    pub senses: Vec<SenseBinding>,
    pub limits: Limits,
    /// How many attempts in a row a turn may have without finishing a step.
    pub max_turn_attempts: u32,
    /// Concurrent turns. Waiting messages and joins use no slots.
    pub max_queued_turns: usize,
    pub notice_backoff: BackoffPolicy,
    pub media: MediaPolicy,
    /// When a turn the model could not answer is tried again while its sense stays connected.
    pub outage_replay: OutageReplayPolicy,
    /// Waits before resending an answer its sense refused with a retryable error, under the
    /// same idempotency key, one per retry. When the last fails, a streamed answer goes out
    /// whole as a new message once; if that fails too, the agent hears of it on its next turn.
    /// Voice doesn't use these: it retries every second for a minute.
    pub outbound_retry_ms: Vec<u64>,
    /// The oldest an unconfirmed answer may be and still be resent on its own. Older, the host
    /// gives it up and tells the agent instead of sending a stale reply out of the blue.
    pub outbound_resend_window_ms: u64,
    /// How long ago a turn may have stopped running and still be replayed when its sense
    /// reconnects. Older, the host abandons it and raises an alert instead of answering a
    /// message again, out of the blue, hours after it was sent. A turn that never started is
    /// replayed whatever its age.
    pub turn_replay_window_ms: u64,
    /// Scrubs why a turn failed before it is stored or logged. The daemon passes its own, which
    /// also knows the vault's values.
    pub redactor: Arc<SecretRedactor>,
    /// Confirmed custody is required before any stored copy is hidden.
    pub chat_vault: Option<Arc<dyn crate::chat_secrets::ChatSecretVault>>,
    /// How long after a secret saved from a chat couldn't be read or its copies hidden to try
    /// again; twice as long each time, up to a day.
    pub chat_vault_retry: std::time::Duration,
    /// How often a running turn renews its typing indicator, and notes that it is still alive.
    /// Senses drop an indicator a while after its last start (Teams, iMessage and Telegram after
    /// two minutes) in case the host dies, so this stays under that or a long turn looks like
    /// the agent stopped answering.
    pub typing_renew_ms: u64,
    /// How long a turn may stand still with nothing alive in it before it goes on from its last
    /// saved step in a new attempt.
    pub stall_ms: u64,
    /// The same for one step of getting ready to ask the model, such as reading the desk. Such a
    /// step names nothing alive in it, and on an overloaded machine it can be slow and still end.
    pub ready_stall_ms: u64,
    /// How long a turn that has to tell somebody what happened may stand still, whatever it waits
    /// for, before a fixed line tells them.
    pub tell_within_ms: u64,
    /// How long someone typing must have been quiet before their message starts a turn, so a
    /// quick burst runs as one. Mid-turn messages don't wait.
    pub settle_ms: u64,
    /// Numbers requests for a yes in order, as older versions did, so a test knows each number.
    pub numbers_in_order: bool,
    /// The build this host runs: its release version and commit. A chat's owed messages are
    /// tried at once on a new build (often the one with the fix), and at growing waits after.
    pub build: String,
}

impl HostConfig {
    pub fn new(agent_id: &str, media: MediaPolicy) -> Self {
        Self {
            agent_id: agent_id.into(),
            lane: "outward".into(),
            model: "default".into(),
            senses: Vec::new(),
            limits: Limits::default(),
            max_turn_attempts: 3,
            max_queued_turns: 64,
            notice_backoff: BackoffPolicy::default(),
            media,
            outage_replay: OutageReplayPolicy::default(),
            outbound_retry_ms: vec![1_000, 4_000, 15_000],
            outbound_resend_window_ms: 600_000,
            turn_replay_window_ms: 1_800_000,
            redactor: Arc::new(SecretRedactor::new()),
            chat_vault: None,
            // The #6108 worker, 2027-01-02: a starting guess, rare enough that a vault refusing
            // a stale unlock isn't asked into a lockout.
            chat_vault_retry: std::time::Duration::from_secs(600),
            typing_renew_ms: 60_000,
            // 3 min: Slugger 12-26, ouroboros#3801, longer than any wait in a turn that isn't
            // named; a starting guess, to be measured from `turn_stalled`.
            stall_ms: 180_000,
            // 10 min: Slugger 12-30, ouroboros#5315. On an overloaded Mac, turns given up at 3 min
            // were ready at 3 to 5.5 min in all, measured; nearly twice that for one step.
            ready_stall_ms: 600_000,
            // 1 min: Slugger 12-31, ouroboros#5702. Someone waits for it; a guess, not measured.
            tell_within_ms: 60_000,
            // 3 s: this lane 12-22, Ari's "**4" fix came 2.6 s after its typo; one sample measured,
            // the margin a guess.
            settle_ms: 3_000,
            numbers_in_order: false,
            build: format!(
                "{}+{}",
                ouro_core::build::VERSION,
                ouro_core::build::commit()
            ),
        }
    }

    pub fn binding(&self, sense_id: &str) -> Option<&SenseBinding> {
        self.senses.iter().find(|s| s.sense_id == sense_id)
    }

    pub fn binding_for_transport(&self, transport: &str) -> Option<&SenseBinding> {
        self.senses
            .iter()
            .find(|s| s.ceiling_for(transport).is_some())
    }
}
