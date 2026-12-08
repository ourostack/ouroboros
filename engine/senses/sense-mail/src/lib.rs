//! Mail sense (`sense-mail`): built strictly on `ouro-sense-sdk` consuming the canonical
//! `ouro-work-substrate` mail schema, `RSA_PKCS1_OAEP_PADDING` (SHA-256) + AES-256-GCM crypto,
//! auth-failure quarantine ordering, and pluggable WorkSubstrate / IMAP / HEY adapters.
//!
//! **Zero embedded SMTP server.** Any attempt to configure an embedded cleartext `0.0.0.0` SMTP
//! listener fails closed with [`contract::MailConfigError::EmbeddedSmtpRemoved`] pointing to
//! hosted `ouro-work-substrate` (`ouro connect mail`), IMAP, or HEY.

pub mod adapters;
pub mod contract;
pub mod crypto;
pub mod sense;

pub use adapters::{
    HeyAdapter, ImapAdapter, ImapConfig, MailAdapter, MailOutboundRequest, MailPollItem,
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
pub use sense::{MailHandler, MailSense, MailSenseConfig, ShutdownSignal, capabilities};

pub const SENSE_ID: &str = "mail";
pub const TRANSPORT: &str = "mail";
