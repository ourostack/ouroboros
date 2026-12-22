//! Signed Ed25519/X25519 A2A sense plugin (`sense-a2a`) built strictly on `ouro-sense-sdk`.
//!
//! - Wire-compatible with `ouro-friends` A2A envelopes: `did:key` identity, RFC 8785 JCS
//!   canonical JSON, Ed25519 detached signatures, ephemeral X25519 + BLAKE2b-256 +
//!   XChaCha20-Poly1305 sealing, signed `binding: { to, kind, id }` freshness checks, and
//!   dual-key rotation proofs.
//! - Durable restart-safe replay seen-ledger (`seen::FileSeenLedger`).
//! - Signing-key custody (`keystore`, `#1692`): keys live in the OS keychain or an agent vault;
//!   a plaintext key file only by explicit choice on a machine with no keychain, flagged
//!   wherever its custody is reported. Old key files are moved in once, and expiring,
//!   action-scoped `DelegatedCommandScope` grants replace unbounded ones.
//! - Hardened HTTP-edge A2A server (128 KiB cap, per-IP rate limit, unsigned messages rejected
//!   at edge) + offline `friends-relay` client.
//! - A loopback-only `GET /health` ([`health`]): the link to the daemon, peers it can reply to,
//!   sends failing in a row, the last message in, and refused requests with secrets scrubbed.
//! - A peer directory (`peers::load_peers_file`) naming who can be messaged and how, and
//!   outbound delivery judged by the peer's own JSON-RPC answer: a refusal is an error, never
//!   a receipt, and only an unreached peer falls back to its relay.

pub mod crypto;
pub mod health;
pub mod keystore;
pub mod peers;
pub mod relay;
pub mod seen;
pub mod sense;
pub mod server;

pub use crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, BindingRejection, FriendsKind, OpenedEnvelope,
    RotationProof, SealedBlob, SealedEnvelope, StructuredProof, check_envelope_binding,
    decode_did_key, encode_did_key, jcs_bytes, open_sealed_envelope, seal_envelope,
    verify_envelope_signature, verify_rotation_proof,
};
pub use health::{A2AHealth, A2AHealthReport, RequestRejection};
pub use keystore::{
    A2AKeyStore, DelegatedCommandScope, KeyStoreError, MemoryKeyStore, OsKeychainKeyStore,
    VaultBackend, VaultKeyStore, reject_plaintext_key_path,
};
pub use peers::{
    board_file_in, board_for, bundle_state_dir, load_peers_file, peers_file_in, resolve_peers_file,
};
pub use relay::{RelayClient, RelayConfig, RelayMessage};
pub use seen::{FileSeenLedger, MemorySeenLedger, SEEN_RETENTION_MS, SeenLedger};
pub use sense::{A2AConfig, A2AHandler, A2ASense, PeerEndpoint, ShutdownSignal, capabilities};
pub use server::{A2AHttpServer, DirectSendOptions, send_direct};

pub const SENSE_ID: &str = "a2a";
pub const TRANSPORT: &str = "a2a";
pub const MAX_A2A_REQUEST_BYTES: usize = 128 * 1024;
