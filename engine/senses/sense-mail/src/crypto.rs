//! `RSA_PKCS1_OAEP_PADDING` (SHA-256 / MGF1-SHA-256) + AES-256-GCM envelope cryptography.
//!
//! Byte-for-byte wire-compatible with `ourostack/ouro-work-substrate/crates/ouro-work-protocol`:
//! PKCS#1 v1.5 wrapped keys are strictly rejected rather than silently accepted.

use crate::contract::{EncryptedPayload, EnvelopeAlgorithm};
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rand::RngCore;
use rsa::pkcs8::{
    DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding,
};
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use sha2::{Digest, Sha256};

const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    #[error("invalid key: {0}")]
    Key(String),
    #[error("{0} is not valid base64")]
    Base64(&'static str),
    #[error("could not wrap content key: {0}")]
    Wrap(String),
    #[error("could not unwrap content key (must use RSA-OAEP-SHA256): {0}")]
    Unwrap(String),
    #[error("{0} has invalid length")]
    BadLength(&'static str),
    #[error("ciphertext failed AES-256-GCM authentication")]
    Authentication,
}

fn decode(field: &'static str, value: &str) -> Result<Vec<u8>, CryptoError> {
    STANDARD
        .decode(value)
        .map_err(|_| CryptoError::Base64(field))
}

/// Generates a 2048-bit RSA keypair encoded as SPKI / PKCS#8 PEM with deterministic `mail_*` id.
pub fn generate_rsa_keypair(label: &str) -> Result<(String, String, String), CryptoError> {
    let mut rng = rand::rngs::OsRng;
    let priv_key =
        RsaPrivateKey::new(&mut rng, 2048).map_err(|e| CryptoError::Key(e.to_string()))?;
    let pub_key = RsaPublicKey::from(&priv_key);
    let pub_pem = pub_key
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| CryptoError::Key(e.to_string()))?;
    let priv_pem = priv_key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| CryptoError::Key(e.to_string()))?
        .to_string();
    let slug: String = label
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let hash: String = Sha256::digest(pub_pem.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let key_id = format!("mail_{}_{hash}", if slug.is_empty() { "key" } else { slug });
    Ok((key_id, pub_pem, priv_pem))
}

/// Seals `plaintext` with a fresh random AES-256-GCM key wrapped using RSA-OAEP-SHA256.
pub fn encrypt_for_mail_key(
    plaintext: &[u8],
    public_key_pem: &str,
    key_id: &str,
) -> Result<EncryptedPayload, CryptoError> {
    let public_key = RsaPublicKey::from_public_key_pem(public_key_pem)
        .map_err(|e| CryptoError::Key(e.to_string()))?;
    let mut rng = rand::rngs::OsRng;
    let mut content_key = [0u8; 32];
    let mut nonce = [0u8; NONCE_LEN];
    rng.fill_bytes(&mut content_key);
    rng.fill_bytes(&mut nonce);

    let cipher = Aes256Gcm::new(GenericArray::from_slice(&content_key));
    let mut buffer = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(GenericArray::from_slice(&nonce), b"", &mut buffer)
        .map_err(|_| CryptoError::Authentication)?;
    let wrapped = public_key
        .encrypt(&mut rng, Oaep::new::<Sha256>(), &content_key)
        .map_err(|e| CryptoError::Wrap(e.to_string()))?;

    Ok(EncryptedPayload {
        algorithm: EnvelopeAlgorithm::RsaOaepSha256A256Gcm,
        key_id: key_id.to_owned(),
        wrapped_key: STANDARD.encode(wrapped),
        iv: STANDARD.encode(nonce),
        auth_tag: STANDARD.encode(tag),
        ciphertext: STANDARD.encode(buffer),
    })
}

/// Unwraps and decrypts a sealed payload using `RSA_PKCS1_OAEP_PADDING` (SHA-256).
/// Any PKCS#1 v1.5 wrapped key, wrong private key, or tampered ciphertext fails closed.
pub fn decrypt_mail_payload(
    payload: &EncryptedPayload,
    private_key_pem: &str,
) -> Result<Vec<u8>, CryptoError> {
    let private_key = RsaPrivateKey::from_pkcs8_pem(private_key_pem)
        .map_err(|e| CryptoError::Key(e.to_string()))?;
    let content_key = private_key
        .decrypt(
            Oaep::new::<Sha256>(),
            &decode("wrappedKey", &payload.wrapped_key)?,
        )
        .map_err(|e| CryptoError::Unwrap(e.to_string()))?;
    if content_key.len() != 32 {
        return Err(CryptoError::BadLength("contentKey"));
    }
    let nonce = decode("iv", &payload.iv)?;
    if nonce.len() != NONCE_LEN {
        return Err(CryptoError::BadLength("iv"));
    }
    let tag = decode("authTag", &payload.auth_tag)?;
    if tag.len() != TAG_LEN {
        return Err(CryptoError::BadLength("authTag"));
    }
    let mut buffer = decode("ciphertext", &payload.ciphertext)?;
    Aes256Gcm::new(GenericArray::from_slice(&content_key))
        .decrypt_in_place_detached(
            GenericArray::from_slice(&nonce),
            b"",
            &mut buffer,
            GenericArray::from_slice(&tag),
        )
        .map_err(|_| CryptoError::Authentication)?;
    Ok(buffer)
}
