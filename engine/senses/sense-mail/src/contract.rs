//! Canonical `ouro-work-substrate` mail schema, behavioral classification, auth-failure
//! quarantine ordering, and autonomous-send policy gate.
//!
//! Wire-compatible with `ourostack/ouro-work-substrate/crates/ouro-work-protocol`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailConfigError {
    #[error(
        "embedded SMTP server has been removed in v2 (security boundary); use hosted ouro-work-substrate (`ouro connect mail`), IMAP, or HEY"
    )]
    EmbeddedSmtpRemoved,
    #[error("invalid mail configuration: {0}")]
    Invalid(String),
}

/// Rejects any legacy embedded SMTP listener setting immediately at config validation time.
pub fn reject_embedded_smtp(smtp_enabled: bool) -> Result<(), MailConfigError> {
    if smtp_enabled {
        Err(MailConfigError::EmbeddedSmtpRemoved)
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailPlacement {
    Imbox,
    Screener,
    Discarded,
    Quarantine,
    Draft,
    Sent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailCompartmentKind {
    Native,
    Delegated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailAuthenticationState {
    Pass,
    Fail,
    Softfail,
    Neutral,
    None,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailSenderPolicyAction {
    Allow,
    Discard,
    Quarantine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SenderPolicyMatchKind {
    Email,
    Domain,
    Source,
    Thread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvelopeAlgorithm {
    #[serde(rename = "RSA-OAEP-SHA256+A256GCM")]
    RsaOaepSha256A256Gcm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedPayload {
    pub algorithm: EnvelopeAlgorithm,
    pub key_id: String,
    pub wrapped_key: String,
    pub iv: String,
    pub auth_tag: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAuthenticationSummary {
    pub spf: MailAuthenticationState,
    pub dkim: MailAuthenticationState,
    pub dmarc: MailAuthenticationState,
    pub arc: MailAuthenticationState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSenderPolicyMatch {
    pub kind: SenderPolicyMatchKind,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSenderPolicyRecord {
    pub schema_version: u8,
    pub policy_id: String,
    pub agent_id: String,
    pub scope: String,
    #[serde(rename = "match")]
    pub matcher: MailSenderPolicyMatch,
    pub action: MailSenderPolicyAction,
    pub reason: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedMailAddress {
    pub address: String,
    pub agent_id: String,
    pub mailbox_id: String,
    pub compartment_kind: MailCompartmentKind,
    pub compartment_id: String,
    pub key_id: String,
    pub public_key_pem: String,
    pub default_placement: MailPlacement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailClassification {
    pub placement: MailPlacement,
    pub trust_reason: String,
    pub candidate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authentication: Option<MailAuthenticationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAttachmentMeta {
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivateMailEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
    pub from: Vec<String>,
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    pub snippet: String,
    #[serde(default)]
    pub attachments: Vec<MailAttachmentMeta>,
    pub untrusted_content_warning: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadingHeaders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid email address: {0}")]
pub struct InvalidEmailAddress(pub String);

fn is_address_char(c: char) -> bool {
    !c.is_whitespace() && c != '<' && c != '>'
}

fn is_plain_address(value: &str) -> bool {
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty()
        && domain
            .char_indices()
            .any(|(i, c)| c == '.' && i > 0 && i + 1 < domain.len())
}

/// Lowercases an address, unwraps `Name <addr>` / `<addr>`, and rejects invalid syntax.
pub fn normalize_mail_address(address: &str) -> Result<String, InvalidEmailAddress> {
    let lowered = address.trim().to_lowercase();
    let trimmed = lowered
        .strip_prefix('<')
        .unwrap_or(&lowered)
        .strip_suffix('>')
        .unwrap_or(&lowered);
    let body = trimmed.strip_suffix('>').unwrap_or(trimmed);
    let run_start = body
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_address_char(*c))
        .last()
        .map_or(body.len(), |(i, _)| i);
    let run = &body[run_start..];
    let has_inner_at = run
        .char_indices()
        .any(|(i, c)| c == '@' && i > 0 && i + 1 < run.len());
    let candidate = if has_inner_at { run } else { trimmed };
    if is_plain_address(candidate) {
        Ok(candidate.to_owned())
    } else {
        Err(InvalidEmailAddress(address.to_owned()))
    }
}

pub fn mail_threading_headers(
    in_reply_to: Option<&str>,
    references: Option<&[String]>,
) -> ThreadingHeaders {
    let in_reply_to = in_reply_to
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let refs: Vec<String> = references
        .unwrap_or(&[])
        .iter()
        .flat_map(|s| s.split_whitespace())
        .map(str::to_owned)
        .collect();
    ThreadingHeaders {
        in_reply_to,
        references: (!refs.is_empty()).then_some(refs),
    }
}

/// DMARC failure, or both SPF and DKIM failing, is an authentication failure.
pub fn mail_authentication_failed(authentication: Option<&MailAuthenticationSummary>) -> bool {
    authentication.is_some_and(|auth| {
        auth.dmarc == MailAuthenticationState::Fail
            || (auth.spf == MailAuthenticationState::Fail
                && auth.dkim == MailAuthenticationState::Fail)
    })
}

fn policy_scope_applies(policy: &MailSenderPolicyRecord, resolved: &ResolvedMailAddress) -> bool {
    if policy.agent_id != resolved.agent_id {
        return false;
    }
    if policy.scope == "all" {
        return true;
    }
    let kind = match resolved.compartment_kind {
        MailCompartmentKind::Native => "native",
        MailCompartmentKind::Delegated => "delegated",
    };
    policy.scope == kind
        || policy.scope == format!("source:{}", resolved.source.as_deref().unwrap_or(""))
}

fn policy_match_applies(
    matcher: &MailSenderPolicyMatch,
    sender: &str,
    resolved: &ResolvedMailAddress,
) -> bool {
    let normalized_sender = normalize_mail_address(sender).ok();
    match matcher.kind {
        SenderPolicyMatchKind::Source => resolved.source.as_deref() == Some(matcher.value.as_str()),
        SenderPolicyMatchKind::Email => {
            match (normalized_sender, normalize_mail_address(&matcher.value)) {
                (Some(s), Ok(v)) => s == v,
                _ => false,
            }
        }
        SenderPolicyMatchKind::Domain => {
            let domain = normalized_sender
                .as_deref()
                .and_then(|s| s.split('@').nth(1))
                .unwrap_or("");
            domain == matcher.value.trim().to_lowercase().trim_start_matches('@')
        }
        SenderPolicyMatchKind::Thread => false,
    }
}

/// Decides inbound placement. Native mail failing authentication is quarantined BEFORE any
/// sender policy is checked, so a spoofed address can never ride an allow policy into Imbox.
pub fn classify_resolved_mail_placement(
    sender_policies: &[MailSenderPolicyRecord],
    resolved: &ResolvedMailAddress,
    sender: &str,
    authentication: Option<&MailAuthenticationSummary>,
) -> MailClassification {
    let carried = || authentication.cloned();
    if resolved.compartment_kind == MailCompartmentKind::Native
        && mail_authentication_failed(authentication)
    {
        return MailClassification {
            placement: MailPlacement::Quarantine,
            trust_reason: "mail authentication failed".to_owned(),
            candidate: false,
            authentication: carried(),
        };
    }

    if let Some(policy) = sender_policies.iter().find(|candidate| {
        policy_scope_applies(candidate, resolved)
            && policy_match_applies(&candidate.matcher, sender, resolved)
    }) {
        let placement = match policy.action {
            MailSenderPolicyAction::Allow => MailPlacement::Imbox,
            MailSenderPolicyAction::Discard => MailPlacement::Discarded,
            MailSenderPolicyAction::Quarantine => MailPlacement::Quarantine,
        };
        return MailClassification {
            placement,
            trust_reason: format!("sender policy {}: {}", policy.policy_id, policy.reason),
            candidate: false,
            authentication: carried(),
        };
    }

    if resolved.compartment_kind == MailCompartmentKind::Delegated {
        return MailClassification {
            placement: resolved.default_placement,
            trust_reason: format!(
                "delegated source grant {}",
                resolved
                    .source
                    .as_deref()
                    .unwrap_or(&resolved.compartment_id)
            ),
            candidate: false,
            authentication: carried(),
        };
    }

    MailClassification {
        placement: MailPlacement::Screener,
        trust_reason: "native agent mailbox sender needs screener decision".to_owned(),
        candidate: true,
        authentication: carried(),
    }
}

/// Result of enforcing auth-failure quarantine ordering BEFORE decrypting or parsing body bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundMailOutcome {
    /// Quarantined before any decryption or body parsing took place (e.g., auth failure).
    QuarantinedBeforeParse {
        classification: MailClassification,
        reason: &'static str,
    },
    /// Discarded/quarantined by policy (retained for audit, never delivered to model turn).
    RetainedWithoutDelivery { classification: MailClassification },
    /// Unknown sender awaiting family Screener decision (body-safe metadata only).
    ScreenerCandidate {
        classification: MailClassification,
        sender: String,
        subject_redacted: bool,
    },
    /// Allowed into Imbox with decrypted & parsed envelope ready for turn delivery.
    DeliveredToImbox {
        classification: MailClassification,
        envelope: Box<PrivateMailEnvelope>,
    },
}

pub const MAX_RAW_MAIL_BYTES: u64 = 25 * 1024 * 1024;

pub struct InboundMailInput<'a> {
    pub sender_policies: &'a [MailSenderPolicyRecord],
    pub resolved: &'a ResolvedMailAddress,
    pub sender: &'a str,
    pub authentication: Option<&'a MailAuthenticationSummary>,
    pub raw_size: u64,
    pub encrypted: Option<&'a EncryptedPayload>,
    pub plaintext_fallback: Option<&'a PrivateMailEnvelope>,
    pub private_keys: &'a BTreeMap<String, String>,
}

/// Enforces the mandatory RFC section 6 quarantine ordering:
/// 1. Authentication failure on native mail ALWAYS quarantines FIRST — before checking oversize,
///    sender policies, or decrypting/parsing any body content (so malformed body + auth failure
///    always wins as `QuarantinedBeforeParse` without touching the body!).
/// 2. Oversize payloads are quarantined before parsing.
/// 3. Sender policy and Screener classification run before body exposure (Screener never leaks
///    body text).
/// 4. Only `Imbox` messages decrypt and expose `PrivateMailEnvelope`.
pub fn evaluate_inbound_mail(
    input: &InboundMailInput<'_>,
) -> Result<InboundMailOutcome, crate::crypto::CryptoError> {
    // Step 1: Classify BEFORE parsing or decrypting any body bytes.
    let classification = classify_resolved_mail_placement(
        input.sender_policies,
        input.resolved,
        input.sender,
        input.authentication,
    );
    if input.resolved.compartment_kind == MailCompartmentKind::Native
        && mail_authentication_failed(input.authentication)
    {
        return Ok(InboundMailOutcome::QuarantinedBeforeParse {
            classification,
            reason: "authentication_failed",
        });
    }

    // Step 2: Oversize check before decryption/parse.
    if input.raw_size > MAX_RAW_MAIL_BYTES {
        return Ok(InboundMailOutcome::QuarantinedBeforeParse {
            classification: MailClassification {
                placement: MailPlacement::Quarantine,
                trust_reason: format!("mail exceeds {} byte limit", MAX_RAW_MAIL_BYTES),
                candidate: false,
                authentication: input.authentication.cloned(),
            },
            reason: "oversize_payload",
        });
    }

    // Step 3: Policy routing before exposing body content.
    match classification.placement {
        MailPlacement::Quarantine | MailPlacement::Discarded => {
            return Ok(InboundMailOutcome::RetainedWithoutDelivery { classification });
        }
        MailPlacement::Screener => {
            // Screener candidates are strictly body-safe: never decrypt/leak message bodies.
            let sender_norm =
                normalize_mail_address(input.sender).unwrap_or_else(|_| input.sender.to_string());
            return Ok(InboundMailOutcome::ScreenerCandidate {
                classification,
                sender: sender_norm,
                subject_redacted: true,
            });
        }
        MailPlacement::Imbox | MailPlacement::Draft | MailPlacement::Sent => {}
    }

    // Step 4: Decrypt/parse only after authentication and placement allow Imbox delivery.
    let envelope = if let Some(enc) = input.encrypted {
        let priv_pem = input.private_keys.get(&enc.key_id).ok_or_else(|| {
            crate::crypto::CryptoError::Key(format!("missing private key {}", enc.key_id))
        })?;
        let bytes = crate::crypto::decrypt_mail_payload(enc, priv_pem)?;
        serde_json::from_slice::<PrivateMailEnvelope>(&bytes).map_err(|e| {
            crate::crypto::CryptoError::Key(format!("malformed private envelope: {e}"))
        })?
    } else if let Some(plain) = input.plaintext_fallback {
        plain.clone()
    } else {
        return Err(crate::crypto::CryptoError::Key(
            "inbound mail has neither encrypted nor plaintext envelope".into(),
        ));
    };

    Ok(InboundMailOutcome::DeliveredToImbox {
        classification,
        envelope: Box::new(envelope),
    })
}

// ---- Autonomous send policy gate --------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailAutonomyDecisionMode {
    Autonomous,
    ConfirmationRequired,
    Blocked,
    Confirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MailAutonomyDecisionFallback {
    #[serde(rename = "CONFIRM_SEND")]
    ConfirmSend,
    #[serde(rename = "none")]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailAutonomyDecisionCode {
    Allowed,
    ExplicitConfirmation,
    AutonomyPolicyDisabled,
    AutonomyKillSwitch,
    RecipientNotAllowed,
    RecipientLimitExceeded,
    AutonomousRateLimit,
    AgentMismatch,
    NativeMailboxMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAutonomyRateLimit {
    pub max_sends: usize,
    pub window_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAutonomyPolicy {
    pub schema_version: u8,
    pub policy_id: String,
    pub agent_id: String,
    pub mailbox_address: String,
    pub enabled: bool,
    pub kill_switch: bool,
    pub allowed_recipients: Vec<String>,
    pub allowed_domains: Vec<String>,
    pub max_recipients_per_message: usize,
    pub rate_limit: MailAutonomyRateLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAutonomyDecision {
    pub allowed: bool,
    pub mode: MailAutonomyDecisionMode,
    pub code: MailAutonomyDecisionCode,
    pub reason: String,
    pub fallback: MailAutonomyDecisionFallback,
}

/// Evaluates whether an outbound message from the agent's own mailbox may send autonomously
/// or must fall back to explicit `CONFIRM_SEND`.
pub fn evaluate_autonomy_policy(
    policy: &MailAutonomyPolicy,
    agent_id: &str,
    from: &str,
    recipients: &[String],
    recent_send_timestamps_ms: &[u64],
    now_ms: u64,
) -> MailAutonomyDecision {
    let confirm = |code: MailAutonomyDecisionCode, reason: &str| MailAutonomyDecision {
        allowed: false,
        mode: MailAutonomyDecisionMode::ConfirmationRequired,
        code,
        reason: reason.into(),
        fallback: MailAutonomyDecisionFallback::ConfirmSend,
    };
    if policy.agent_id != agent_id {
        return confirm(
            MailAutonomyDecisionCode::AgentMismatch,
            "policy agent mismatch",
        );
    }
    let from_norm = normalize_mail_address(from).unwrap_or_default();
    let expected_from = normalize_mail_address(&policy.mailbox_address).unwrap_or_default();
    if from_norm.is_empty() || from_norm != expected_from {
        return confirm(
            MailAutonomyDecisionCode::NativeMailboxMismatch,
            "autonomous sending applies only to the agent's own native mailbox",
        );
    }
    if policy.kill_switch {
        return confirm(
            MailAutonomyDecisionCode::AutonomyKillSwitch,
            "kill switch engaged",
        );
    }
    if !policy.enabled {
        return confirm(
            MailAutonomyDecisionCode::AutonomyPolicyDisabled,
            "autonomy disabled",
        );
    }
    if recipients.is_empty() || recipients.len() > policy.max_recipients_per_message {
        return confirm(
            MailAutonomyDecisionCode::RecipientLimitExceeded,
            "recipient count exceeds autonomous limit",
        );
    }
    let allowed_addrs: Vec<String> = policy
        .allowed_recipients
        .iter()
        .filter_map(|r| normalize_mail_address(r).ok())
        .collect();
    let allowed_domains: Vec<String> = policy
        .allowed_domains
        .iter()
        .map(|d| {
            d.trim()
                .to_ascii_lowercase()
                .trim_start_matches('@')
                .to_string()
        })
        .collect();
    for r in recipients {
        let Ok(norm) = normalize_mail_address(r) else {
            return confirm(
                MailAutonomyDecisionCode::RecipientNotAllowed,
                "invalid recipient",
            );
        };
        let dom = norm.split('@').nth(1).unwrap_or("");
        if !allowed_addrs.contains(&norm) && !allowed_domains.iter().any(|d| d == dom) {
            return confirm(
                MailAutonomyDecisionCode::RecipientNotAllowed,
                "recipient not in autonomous allowlist",
            );
        }
    }
    let cutoff = now_ms.saturating_sub(policy.rate_limit.window_ms);
    let recent = recent_send_timestamps_ms
        .iter()
        .filter(|&&t| t >= cutoff)
        .count();
    if recent >= policy.rate_limit.max_sends {
        return confirm(
            MailAutonomyDecisionCode::AutonomousRateLimit,
            "autonomous send rate limit reached",
        );
    }
    MailAutonomyDecision {
        allowed: true,
        mode: MailAutonomyDecisionMode::Autonomous,
        code: MailAutonomyDecisionCode::Allowed,
        reason: "allowed by autonomous send policy".into(),
        fallback: MailAutonomyDecisionFallback::None,
    }
}
