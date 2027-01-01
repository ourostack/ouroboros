//! Signed Ed25519/X25519 A2A sense plugin (`sense-a2a`) built strictly on `ouro-sense-sdk`.
//!
//! - Wire-compatible with `ouro-friends` A2A envelopes: `did:key` identity, RFC 8785 JCS
//!   canonical JSON, Ed25519 detached signatures, ephemeral X25519 + BLAKE2b-256 +
//!   XChaCha20-Poly1305 sealing, and signed `binding: { to, kind, id }` freshness checks.
//! - Follows a trusted peer that changes its key on purpose ([`handoff`]).
//! - Durable restart-safe replay seen-ledger (`seen::FileSeenLedger`).
//! - Signing-key custody (`keystore`, `#1692`): keys live in the OS keychain;
//!   a plaintext key file only by explicit choice on a machine with no keychain, flagged
//!   wherever its custody is reported. Old key files are moved in once.
//! - Hardened HTTP-edge A2A server (1 MiB cap, per-IP rate limit, unsigned messages rejected
//!   at edge), and a relay for peers it has no direct route to ([`relay`]).
//! - A loopback-only `GET /health` ([`health`]): the link to the daemon, peers it can reply to,
//!   sends failing in a row, the last message in, and refused requests with secrets scrubbed.
//! - A peer directory (`peers::load_peers_file`) naming who can be messaged and how, and
//!   outbound delivery judged by the peer's own JSON-RPC answer: a refusal is an error, never
//!   a receipt, and only an unreached peer's message goes to the relay.

mod attachments;
pub mod crypto;
pub mod handoff;
pub mod health;
pub mod keystore;
pub mod peers;
pub mod program;
pub mod relay;
pub mod seen;
pub mod sense;
pub mod server;
mod status;
pub mod vault_key;

pub use crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, BindingRejection, FriendsKind, OpenedEnvelope,
    SealedBlob, SealedEnvelope, StructuredProof, check_envelope_binding, decode_did_key,
    encode_did_key, jcs_bytes, open_sealed_envelope, seal_envelope, verify_envelope_signature,
};
pub use handoff::{KEY_HANDOFFS_FIELD, KeyHandoff, PeerFiles};
pub use health::{A2AHealth, A2AHealthReport, RequestRejection};
pub use keystore::{
    A2AKeyStore, KeyStoreError, MemoryKeyStore, OsKeychainKeyStore, reject_plaintext_key_path,
};
pub use peers::{
    board_file_in, board_for, bundle_of, bundle_state_dir, load_peers_file, lost_own_did,
    peers_file_in, publish_own_did, publish_own_dids, published_own_did, relay_in,
    resolve_peers_file, set_relay,
};
pub use program::DaemonProgram;
pub use relay::{RelayClient, RelayError};
pub use seen::{FileSeenLedger, MemorySeenLedger, SEEN_RETENTION_MS, SeenLedger};
pub use sense::{
    A2AConfig, A2AHandler, A2ASense, Arrival, PeerEndpoint, ShutdownSignal, capabilities,
};
pub use server::{A2AHttpServer, DirectSendOptions, send_direct};

pub const SENSE_ID: &str = "a2a";
pub const TRANSPORT: &str = "a2a";
/// #4015, 2026-12-27: match friends-relay's DEFAULT_MAX_BODY_BYTES on both routes.
pub const MAX_A2A_REQUEST_BYTES: usize = 1024 * 1024;
