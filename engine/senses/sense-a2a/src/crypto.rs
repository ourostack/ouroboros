//! `ouro-friends`-compatible Ed25519/X25519 envelope cryptography, `did:key`, RFC 8785 JCS
//! canonical JSON, signed `binding` freshness checks, and dual-key rotation proofs.

use crate::seen::SeenLedger;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const DEFAULT_MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const DEFAULT_DELEGATED_MAX_AGE_MS: u64 = 10 * 60 * 1000;
pub const DEFAULT_MAX_FUTURE_SKEW_MS: u64 = 2 * 60 * 1000;

const ED25519_MULTICODEC: [u8; 2] = [0xed, 0x01];
const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Base58btc encoding (used for `did:key:z...` multibase keys).
pub fn base58_encode(input: &[u8]) -> String {
    let leading_zeros = input.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::new();
    for &byte in input {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(leading_zeros + digits.len());
    for _ in 0..leading_zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(BASE58_ALPHABET[usize::from(d)] as char);
    }
    out
}

/// Base58btc decoding; returns `None` on invalid characters.
pub fn base58_decode(input: &str) -> Option<Vec<u8>> {
    if input.is_empty() {
        return None;
    }
    let leading_ones = input.bytes().take_while(|&b| b == b'1').count();
    let mut bytes: Vec<u8> = Vec::new();
    for b in input.bytes() {
        let val = BASE58_ALPHABET.iter().position(|&c| c == b)? as u32;
        let mut carry = val;
        for byte in &mut bytes {
            carry += u32::from(*byte) * 58;
            *byte = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let mut out = vec![0u8; leading_ones];
    out.extend(bytes.into_iter().rev());
    Some(out)
}

/// Encodes a 32-byte Ed25519 public key into a `did:key:z...` DID string.
pub fn encode_did_key(ed25519_public: &[u8; 32]) -> String {
    let mut prefixed = [0u8; 34];
    prefixed[..2].copy_from_slice(&ED25519_MULTICODEC);
    prefixed[2..].copy_from_slice(ed25519_public);
    format!("did:key:z{}", base58_encode(&prefixed))
}

/// Decodes a `did:key:z...` DID string back into its 32-byte Ed25519 public key.
pub fn decode_did_key(did: &str) -> Option<[u8; 32]> {
    let multibase = did.strip_prefix("did:key:z")?;
    let raw = base58_decode(multibase)?;
    if raw.len() != 34 || raw[..2] != ED25519_MULTICODEC {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&raw[2..]);
    // Verify it is a valid curve point.
    let _ = VerifyingKey::from_bytes(&key).ok()?;
    Some(key)
}

/// Converts an Ed25519 public key to its corresponding X25519 Montgomery public key
/// (matching libsodium `crypto_sign_ed25519_pk_to_curve25519`).
pub fn x25519_public_from_ed25519(ed25519_public: &[u8; 32]) -> Option<[u8; 32]> {
    let vk = VerifyingKey::from_bytes(ed25519_public).ok()?;
    Some(vk.to_montgomery().to_bytes())
}

/// Converts an Ed25519 32-byte seed to its X25519 static secret scalar bytes
/// (matching libsodium `crypto_sign_ed25519_sk_to_curve25519`).
pub fn x25519_secret_from_ed25519_seed(seed: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(SigningKey::from_bytes(seed).to_scalar_bytes())
}

/// An agent's A2A cryptographic identity derived deterministically from a zeroized 32-byte seed.
#[derive(Clone)]
pub struct A2AIdentity {
    seed: Zeroizing<[u8; 32]>,
    pub did: String,
    pub key_id: String,
    pub ed25519_public: [u8; 32],
    x25519_secret: Zeroizing<[u8; 32]>,
    pub x25519_public: [u8; 32],
}

impl std::fmt::Debug for A2AIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2AIdentity")
            .field("did", &self.did)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl A2AIdentity {
    pub fn from_seed(seed: Zeroizing<[u8; 32]>) -> Self {
        let sk = SigningKey::from_bytes(&seed);
        let ed25519_public = sk.verifying_key().to_bytes();
        let did = encode_did_key(&ed25519_public);
        let frag = did.strip_prefix("did:key:").unwrap_or(&did);
        let key_id = format!("{did}#{frag}");
        let x25519_secret = Zeroizing::new(sk.to_scalar_bytes());
        let x25519_public = PublicKey::from(&StaticSecret::from(*x25519_secret)).to_bytes();
        Self {
            seed,
            did,
            key_id,
            ed25519_public,
            x25519_secret,
            x25519_public,
        }
    }

    pub fn generate() -> Result<Self, String> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed).map_err(|e| format!("os rng failed: {e}"))?;
        Ok(Self::from_seed(seed))
    }

    pub fn ed25519_seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn x25519_secret(&self) -> &[u8; 32] {
        &self.x25519_secret
    }
}

/// RFC 8785 JCS canonical JSON byte serialization (key-sorted by UTF-16 code units).
pub fn jcs_bytes(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    write_jcs(value, &mut out);
    out.into_bytes()
}

fn write_jcs(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(ks) = serde_json::to_string(k) {
                    out.push_str(&ks);
                }
                out.push(':');
                write_jcs(val, out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_jcs(item, out);
            }
            out.push(']');
        }
        other => {
            if let Ok(s) = serde_json::to_string(other) {
                out.push_str(&s);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FriendsKind {
    ProfileShare,
    MissionShare,
    Coordination,
    Message,
}

impl FriendsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FriendsKind::ProfileShare => "profile_share",
            FriendsKind::MissionShare => "mission_share",
            FriendsKind::Coordination => "coordination",
            FriendsKind::Message => "message",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "profile_share" => Some(Self::ProfileShare),
            "mission_share" => Some(Self::MissionShare),
            "coordination" => Some(Self::Coordination),
            "message" => Some(Self::Message),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredProof {
    pub alg: String,
    pub sig: String,
    pub signer_did: String,
    pub signer_key_id: String,
    pub canon: String,
}

impl StructuredProof {
    pub fn serialize(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
}

fn without_proof(envelope: &Value) -> Value {
    match envelope {
        Value::Object(map) => {
            let mut rest = map.clone();
            rest.remove("proof");
            Value::Object(rest)
        }
        other => other.clone(),
    }
}

/// Signs an envelope using Ed25519 over the JCS bytes (with `proof` excluded).
pub fn sign_envelope(
    envelope: &Value,
    seed: &[u8; 32],
    signer_did: &str,
    signer_key_id: &str,
) -> StructuredProof {
    let key = SigningKey::from_bytes(seed);
    let sig = key.sign(&jcs_bytes(&without_proof(envelope)));
    StructuredProof {
        alg: "EdDSA".into(),
        sig: STANDARD.encode(sig.to_bytes()),
        signer_did: signer_did.into(),
        signer_key_id: signer_key_id.into(),
        canon: "JCS".into(),
    }
}

/// Verifies an envelope's Ed25519 JCS signature; returns `false` on any malformed or forged input.
pub fn verify_envelope_signature(envelope: &Value, signer_public: &[u8; 32]) -> bool {
    let Some(proof_slot) = envelope.get("proof") else {
        return false;
    };
    let proof: StructuredProof = match proof_slot {
        Value::String(s) => match serde_json::from_str(s) {
            Ok(p) => p,
            Err(_) => return false,
        },
        Value::Object(_) => match serde_json::from_value(proof_slot.clone()) {
            Ok(p) => p,
            Err(_) => return false,
        },
        _ => return false,
    };
    if proof.alg != "EdDSA" || proof.canon != "JCS" {
        return false;
    }
    if decode_did_key(&proof.signer_did) != Some(*signer_public) {
        return false;
    }
    let Ok(sig_bytes) = STANDARD.decode(&proof.sig) else {
        return false;
    };
    let Ok(sig_arr) = <[u8; 64]>::try_from(sig_bytes.as_slice()) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(signer_public) else {
        return false;
    };
    vk.verify(
        &jcs_bytes(&without_proof(envelope)),
        &Signature::from_bytes(&sig_arr),
    )
    .is_ok()
}

/// Wire-compatible sealed blob (`v: 1`, ephemeral X25519 pubkey, 24-byte nonce, ciphertext).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SealedBlob {
    pub v: u32,
    pub e_pk: String,
    pub n: String,
    pub ct: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedEnvelope {
    pub v: u32,
    pub sealed: SealedBlob,
}

fn derive_seal_key(shared: &[u8; 32], e_pk: &[u8], recipient_pub: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut hasher = Blake2b::<U32>::new();
    hasher.update(shared);
    hasher.update(e_pk);
    hasher.update(recipient_pub);
    let out: [u8; 32] = hasher.finalize().into();
    Zeroizing::new(out)
}

fn seal_aad(recipient_did: &str, v: u32) -> Vec<u8> {
    jcs_bytes(&json!({ "recipientDid": recipient_did, "v": v }))
}

fn scalarmult(secret: &[u8; 32], public: &[u8; 32]) -> Option<[u8; 32]> {
    let shared = StaticSecret::from(*secret).diffie_hellman(&PublicKey::from(*public));
    shared.was_contributory().then(|| shared.to_bytes())
}

/// The id of `text` sent under `key`: the same for each try, so the peer takes only the first.
/// Other words under the same key are another message and must never be dropped as a repeat.
pub fn message_id(from_did: &str, recipient_did: &str, key: &str, text: &str) -> String {
    let named = jcs_bytes(&json!([from_did, recipient_did, key, text]));
    URL_SAFE_NO_PAD.encode(&Sha256::digest(named)[..16])
}

/// Seals an envelope under a new id of its own (see [`seal_envelope_as`]).
pub fn seal_envelope(
    envelope: &Value,
    kind: FriendsKind,
    from: &A2AIdentity,
    recipient_did: &str,
    recipient_x25519_public: &[u8; 32],
) -> Result<SealedEnvelope, String> {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| format!("rng failed: {e}"))?;
    let id = URL_SAFE_NO_PAD.encode(id);
    seal_envelope_as(
        envelope,
        kind,
        from,
        recipient_did,
        recipient_x25519_public,
        &id,
    )
}

/// Sign-then-seal: attaches signed `binding: { to, kind, id }`, signs with Ed25519, and seals
/// with ephemeral X25519 + BLAKE2b-256 + XChaCha20-Poly1305 to `recipient_x25519_public`.
pub fn seal_envelope_as(
    envelope: &Value,
    kind: FriendsKind,
    from: &A2AIdentity,
    recipient_did: &str,
    recipient_x25519_public: &[u8; 32],
    binding_id: &str,
) -> Result<SealedEnvelope, String> {
    let Value::Object(fields) = envelope else {
        return Err("envelope must be a JSON object".into());
    };
    if fields.contains_key("binding") {
        return Err("`binding` is a reserved envelope field".into());
    }
    let mut eph_secret = Zeroizing::new([0u8; 32]);
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut *eph_secret).map_err(|e| format!("rng failed: {e}"))?;
    getrandom::fill(&mut nonce).map_err(|e| format!("rng failed: {e}"))?;

    let mut bound = fields.clone();
    bound.insert(
        "binding".into(),
        json!({ "to": recipient_did, "kind": kind.as_str(), "id": binding_id }),
    );
    let bound_val = Value::Object(bound);
    let proof = sign_envelope(&bound_val, from.ed25519_seed(), &from.did, &from.key_id);
    let mut with_proof = bound_val.as_object().cloned().unwrap_or_default();
    with_proof.insert("proof".into(), Value::String(proof.serialize()?));

    let mut plain = Map::new();
    plain.insert("envelope".into(), Value::Object(with_proof));
    plain.insert("signature".into(), Value::String(proof.sig));
    plain.insert("signerDid".into(), Value::String(proof.signer_did));
    plain.insert("signerKeyId".into(), Value::String(proof.signer_key_id));
    plain.insert("recipient".into(), Value::String(recipient_did.into()));
    plain.insert("v".into(), Value::from(1u32));
    plain.insert("friendsKind".into(), Value::String(kind.as_str().into()));
    let plain_bytes = serde_json::to_vec(&Value::Object(plain)).map_err(|e| e.to_string())?;

    let e_pk = PublicKey::from(&StaticSecret::from(*eph_secret)).to_bytes();
    let shared = scalarmult(&eph_secret, recipient_x25519_public)
        .ok_or_else(|| "invalid recipient X25519 key (low-order point)".to_string())?;
    let key = derive_seal_key(&shared, &e_pk, recipient_x25519_public);
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let aad = seal_aad(recipient_did, 1);
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &plain_bytes,
                aad: &aad,
            },
        )
        .map_err(|_| "seal encryption failed".to_string())?;

    Ok(SealedEnvelope {
        v: 1,
        sealed: SealedBlob {
            v: 1,
            e_pk: STANDARD.encode(e_pk),
            n: STANDARD.encode(nonce),
            ct: STANDARD.encode(ct),
        },
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenedEnvelope {
    pub envelope: Value,
    pub from_agent_id: String,
    pub signer_did: String,
    pub signer_key_id: String,
    pub friends_kind: FriendsKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    #[error("unseal failed")]
    UnsealFailed,
    #[error("malformed sealed plaintext")]
    MalformedPlaintext,
    #[error("sealed recipient mismatch")]
    RecipientMismatch,
}

/// Unseals a `SealedEnvelope` addressed to `recipient`. Does NOT verify the Ed25519 signature;
/// callers must resolve/pin the signer DID and call `verify_envelope_signature` +
/// `check_envelope_binding` before accepting the message.
pub fn open_sealed_envelope(
    sealed: &SealedEnvelope,
    recipient: &A2AIdentity,
) -> Result<OpenedEnvelope, OpenError> {
    if sealed.v != 1 || sealed.sealed.v != 1 {
        return Err(OpenError::UnsealFailed);
    }
    let e_pk_bytes = STANDARD
        .decode(&sealed.sealed.e_pk)
        .map_err(|_| OpenError::UnsealFailed)?;
    let nonce_bytes = STANDARD
        .decode(&sealed.sealed.n)
        .map_err(|_| OpenError::UnsealFailed)?;
    let ct_bytes = STANDARD
        .decode(&sealed.sealed.ct)
        .map_err(|_| OpenError::UnsealFailed)?;
    let e_pk: [u8; 32] = e_pk_bytes.try_into().map_err(|_| OpenError::UnsealFailed)?;
    let nonce: [u8; 24] = nonce_bytes
        .try_into()
        .map_err(|_| OpenError::UnsealFailed)?;

    let shared = scalarmult(recipient.x25519_secret(), &e_pk).ok_or(OpenError::UnsealFailed)?;
    let key = derive_seal_key(&shared, &e_pk, &recipient.x25519_public);
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let aad = seal_aad(&recipient.did, sealed.sealed.v);
    let plain_bytes = cipher
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &ct_bytes,
                aad: &aad,
            },
        )
        .map_err(|_| OpenError::UnsealFailed)?;

    let parsed: Value =
        serde_json::from_slice(&plain_bytes).map_err(|_| OpenError::MalformedPlaintext)?;
    let obj = parsed.as_object().ok_or(OpenError::MalformedPlaintext)?;
    let envelope = obj
        .get("envelope")
        .filter(|e| e.is_object())
        .ok_or(OpenError::MalformedPlaintext)?;
    let signer_did = obj
        .get("signerDid")
        .and_then(Value::as_str)
        .ok_or(OpenError::MalformedPlaintext)?;
    let kind_str = obj
        .get("friendsKind")
        .and_then(Value::as_str)
        .ok_or(OpenError::MalformedPlaintext)?;
    let friends_kind = FriendsKind::parse(kind_str).ok_or(OpenError::MalformedPlaintext)?;
    if obj.get("recipient").and_then(Value::as_str) != Some(recipient.did.as_str()) {
        return Err(OpenError::RecipientMismatch);
    }
    Ok(OpenedEnvelope {
        envelope: envelope.clone(),
        from_agent_id: envelope
            .get("fromAgentId")
            .and_then(Value::as_str)
            .unwrap_or(signer_did)
            .to_string(),
        signer_did: signer_did.to_string(),
        signer_key_id: obj
            .get("signerKeyId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        friends_kind,
    })
}

// ---- Signed binding, freshness, and replay checks ---------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct BindingOptions {
    pub reject_unbound_envelopes: bool,
    pub max_age_ms: u64,
    pub delegated_max_age_ms: u64,
    pub max_future_skew_ms: u64,
}

impl Default for BindingOptions {
    fn default() -> Self {
        Self {
            reject_unbound_envelopes: true,
            max_age_ms: DEFAULT_MAX_AGE_MS,
            delegated_max_age_ms: DEFAULT_DELEGATED_MAX_AGE_MS,
            max_future_skew_ms: DEFAULT_MAX_FUTURE_SKEW_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingRejection {
    MalformedBinding,
    SignedRecipientMismatch,
    SignedKindMismatch,
    StaleEnvelope,
    StaleDelegation,
    UnboundEnvelope,
    Replayed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingOutcome {
    Accepted {
        binding_id: String,
        seen_key: String,
    },
    Rejected(BindingRejection),
}

fn is_valid_binding_id(id: &str) -> bool {
    id.len() == 22
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Checks signed `binding`, recipient DID, kind, freshness window, and replay seen-ledger.
pub fn check_envelope_binding(
    opened: &OpenedEnvelope,
    recipient_did: &str,
    seen: &dyn SeenLedger,
    now_ms: u64,
    opts: &BindingOptions,
) -> BindingOutcome {
    let env = &opened.envelope;
    let is_elevated = env.get("onBehalfOf").is_some() || env.get("approvalAnswer").is_some();

    let Some(binding) = env.get("binding").and_then(Value::as_object) else {
        return BindingOutcome::Rejected(BindingRejection::UnboundEnvelope);
    };
    if binding.len() != 3 {
        return BindingOutcome::Rejected(BindingRejection::MalformedBinding);
    }
    let (Some(to), Some(kind), Some(id)) = (
        binding.get("to").and_then(Value::as_str),
        binding.get("kind").and_then(Value::as_str),
        binding.get("id").and_then(Value::as_str),
    ) else {
        return BindingOutcome::Rejected(BindingRejection::MalformedBinding);
    };
    if !is_valid_binding_id(id) {
        return BindingOutcome::Rejected(BindingRejection::MalformedBinding);
    }
    if to != recipient_did {
        return BindingOutcome::Rejected(BindingRejection::SignedRecipientMismatch);
    }
    if kind != opened.friends_kind.as_str() {
        return BindingOutcome::Rejected(BindingRejection::SignedKindMismatch);
    }

    // Freshness check on `issuedAtMs` (epoch ms) or ISO-8601 `issuedAt`.
    let Some(issued_ms) = extract_issued_at_ms(env) else {
        return BindingOutcome::Rejected(if is_elevated {
            BindingRejection::StaleDelegation
        } else {
            BindingRejection::StaleEnvelope
        });
    };
    let max_age = if is_elevated {
        opts.delegated_max_age_ms
            .min(crate::seen::SEEN_RETENTION_MS)
    } else {
        opts.max_age_ms.min(DEFAULT_MAX_AGE_MS)
    };
    let max_skew = opts.max_future_skew_ms.min(DEFAULT_MAX_FUTURE_SKEW_MS);
    if now_ms.saturating_sub(issued_ms) > max_age || issued_ms.saturating_sub(now_ms) > max_skew {
        return BindingOutcome::Rejected(if is_elevated {
            BindingRejection::StaleDelegation
        } else {
            BindingRejection::StaleEnvelope
        });
    }

    let seen_key = format!("mid:{}:{id}", opened.signer_did);
    if seen.is_seen(&seen_key) {
        return BindingOutcome::Rejected(BindingRejection::Replayed);
    }
    BindingOutcome::Accepted {
        binding_id: id.into(),
        seen_key,
    }
}

fn extract_issued_at_ms(env: &Value) -> Option<u64> {
    if let Some(ms) = env.get("issuedAtMs").and_then(Value::as_u64) {
        return Some(ms);
    }
    let iso = env.get("issuedAt").and_then(Value::as_str)?;
    parse_iso8601_utc_ms(iso)
}

/// Parses `YYYY-MM-DDTHH:MM:SS(.sss)?Z` into Unix epoch milliseconds safely (no overflow).
pub fn parse_iso8601_utc_ms(text: &str) -> Option<u64> {
    let body = text.strip_suffix('Z')?;
    let (date, time) = body.split_once('T')?;
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    if dp.next().is_some()
        || !(1970..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
    {
        return None;
    }
    let (hms, frac_str) = match time.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time, ""),
    };
    let mut tp = hms.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let s: i64 = tp.next()?.parse().ok()?;
    if tp.next().is_some()
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=59).contains(&s)
    {
        return None;
    }
    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac: String = frac_str.chars().take(3).collect();
    let millis: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<3}").parse().ok()?
    };
    let days = days_from_civil(y, mo, d);
    let total = days
        .checked_mul(86_400_000)?
        .checked_add(h * 3_600_000)?
        .checked_add(mi * 60_000)?
        .checked_add(s * 1_000)?
        .checked_add(millis)?;
    u64::try_from(total).ok()
}

/// Formats Unix epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ`, the `issuedAt` every friends
/// peer reads (the TypeScript harness refuses a message without it).
pub fn format_iso8601_utc_ms(ms: u64) -> String {
    let days = i64::try_from(ms / 86_400_000).unwrap_or(0);
    let rem = ms % 86_400_000;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

/// The plaintext of a friends `message`, as every friends peer reads it.
pub fn message_envelope(from_did: &str, text: &str, now_ms: u64) -> Value {
    json!({ "fromAgentId": from_did, "text": text, "issuedAt": format_iso8601_utc_ms(now_ms) })
}

/// The JSON-RPC request that carries one sealed envelope. The data part names its recipient
/// (friends peers refuse a part without it), and the peer is asked to answer once it has taken
/// the message rather than after its turn: its reply, if any, comes back as its own message.
pub fn message_send_request(
    id: &str,
    method: &str,
    sealed: &SealedEnvelope,
    recipient_did: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": {
            "message": {
                "kind": "message",
                "role": "ROLE_AGENT",
                "parts": [{"kind": "data", "data": {"v": sealed.v, "sealed": sealed.sealed, "recipientDid": recipient_did}}]
            },
            "configuration": {"returnImmediately": true, "blocking": false}
        }
    })
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---- Dual-key rotation proof (RFC section 5.4 / finding #22) ----------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotationProof {
    pub old_did: String,
    pub new_did: String,
    pub issued_at_ms: u64,
    pub old_key_sig: String,
    pub new_key_sig: String,
}

impl RotationProof {
    pub fn create(old: &A2AIdentity, new: &A2AIdentity, issued_at_ms: u64) -> Self {
        let statement = rotation_statement(&old.did, &new.did, issued_at_ms);
        let old_sig = SigningKey::from_bytes(old.ed25519_seed()).sign(&statement);
        let new_sig = SigningKey::from_bytes(new.ed25519_seed()).sign(&statement);
        Self {
            old_did: old.did.clone(),
            new_did: new.did.clone(),
            issued_at_ms,
            old_key_sig: STANDARD.encode(old_sig.to_bytes()),
            new_key_sig: STANDARD.encode(new_sig.to_bytes()),
        }
    }
}

fn rotation_statement(old_did: &str, new_did: &str, issued_at_ms: u64) -> Vec<u8> {
    jcs_bytes(&json!({
        "context": "ouro.friends.did-rotation.v1",
        "oldDid": old_did,
        "newDid": new_did,
        "issuedAtMs": issued_at_ms,
    }))
}

/// Verifies BOTH the old key's handoff signature AND the new key's successor proof, plus
/// monotonic timestamp advancement past `last_rotation_ms`.
pub fn verify_rotation_proof(proof: &RotationProof, last_rotation_ms: u64) -> bool {
    if proof.old_did == proof.new_did || proof.issued_at_ms <= last_rotation_ms {
        return false;
    }
    let (Some(old_pub), Some(new_pub)) = (
        decode_did_key(&proof.old_did),
        decode_did_key(&proof.new_did),
    ) else {
        return false;
    };
    let (Ok(old_vk), Ok(new_vk)) = (
        VerifyingKey::from_bytes(&old_pub),
        VerifyingKey::from_bytes(&new_pub),
    ) else {
        return false;
    };
    let (Ok(old_raw), Ok(new_raw)) = (
        STANDARD.decode(&proof.old_key_sig),
        STANDARD.decode(&proof.new_key_sig),
    ) else {
        return false;
    };
    let (Ok(old_arr), Ok(new_arr)) = (
        <[u8; 64]>::try_from(old_raw.as_slice()),
        <[u8; 64]>::try_from(new_raw.as_slice()),
    ) else {
        return false;
    };
    let stmt = rotation_statement(&proof.old_did, &proof.new_did, proof.issued_at_ms);
    old_vk
        .verify(&stmt, &Signature::from_bytes(&old_arr))
        .is_ok()
        && new_vk
            .verify(&stmt, &Signature::from_bytes(&new_arr))
            .is_ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod iso_tests {
    use super::*;

    #[test]
    fn issued_at_is_the_iso_time_friends_peers_read_and_parses_back() {
        for ms in [0, 951_782_400_000, 1_797_602_103_187, 4_102_444_799_999] {
            let iso = format_iso8601_utc_ms(ms);
            assert_eq!(parse_iso8601_utc_ms(&iso), Some(ms), "{iso}");
        }
        assert_eq!(
            format_iso8601_utc_ms(1_797_602_103_187),
            "2026-12-18T13:55:03.187Z"
        );
        assert_eq!(
            format_iso8601_utc_ms(951_782_400_000),
            "2000-02-29T00:00:00.000Z"
        );
        let env = message_envelope("did:key:zA", "hi", 1_797_602_103_187);
        assert_eq!(env["issuedAt"], "2026-12-18T13:55:03.187Z");
        assert!(env.get("issuedAtMs").is_none());
    }
}
