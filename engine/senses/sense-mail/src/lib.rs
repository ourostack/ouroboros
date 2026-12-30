//! Mail sense (`sense-mail`): built strictly on `ouro-sense-sdk` consuming the canonical
//! `ouro-work-substrate` mail schema, `RSA_PKCS1_OAEP_PADDING` (SHA-256) + AES-256-GCM crypto,
//! auth-failure quarantine ordering, and pluggable WorkSubstrate / IMAP / HEY adapters.
//!
//! **Zero embedded SMTP server.** Any attempt to configure an embedded cleartext `0.0.0.0` SMTP
//! listener fails closed with [`contract::MailConfigError::EmbeddedSmtpRemoved`] pointing to
//! hosted `ouro-work-substrate` (`ouro connect mail`), IMAP, or HEY.
//!
//! **Replies thread like mail.** A reply carries the subject, `In-Reply-To` and `References`
//! of the message it answers ([`threads`]), kept under the bundle state directory so they
//! survive a restart. Screener notices are owner-private ([`OWNER_PRIVATE_SCREENER`]): a reply
//! to one is acknowledged and never emailed to the unscreened sender.
//!
//! **Health on loopback.** With `--health-listen`, the sense serves `GET /health` ([`health`]) to
//! callers on this machine: its link to the daemon, sends and mailbox reads failing in a row,
//! and when mail last arrived, as counts and times only.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod adapters;
pub mod contract;
pub mod crypto;
pub mod health;
pub mod policy;
pub mod sense;
pub mod threads;

pub use adapters::{
    HeyAdapter, ImapAdapter, ImapConfig, MailAdapter, MailOutboundRequest, MailPoll, MailPollItem,
    WorkSubstrateAdapter, WorkSubstrateConfig,
};
pub use contract::{
    EncryptedPayload, EnvelopeAlgorithm, InboundMailInput, MailAuthenticationState,
    MailAuthenticationSummary, MailAutonomyDecision, MailAutonomyDecisionCode,
    MailAutonomyDecisionFallback, MailAutonomyDecisionMode, MailAutonomyPolicy, MailClassification,
    MailCompartmentKind, MailConfigError, MailPlacement, MailSenderPolicyAction,
    MailSenderPolicyMatch, MailSenderPolicyRecord, PrivateMailEnvelope, ResolvedMailAddress,
    SenderPolicyMatchKind, classify_resolved_mail_placement, evaluate_autonomy_policy,
    evaluate_inbound_mail, mail_authentication_failed, mail_threading_headers,
    normalize_mail_address, reject_embedded_smtp,
};
pub use crypto::{CryptoError, decrypt_mail_payload, encrypt_for_mail_key, generate_rsa_keypair};
pub use health::{HealthServer, MailHealth, MailHealthReport};
pub use policy::load_autonomy_policy;
pub use sense::{
    MailHandler, MailSense, MailSenseConfig, OWNER_PRIVATE_PREFIX, OWNER_PRIVATE_SCREENER,
    SCREENER_SENDER_ID, ShutdownSignal, capabilities,
};
pub use threads::{
    ReplyContext, ReplyHeaders, ThreadBook, bundle_state_dir, resolve_threads_file, threads_file_in,
};

pub const SENSE_ID: &str = "mail";
pub const TRANSPORT: &str = "mail";
