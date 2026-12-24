//! Bitwarden's encryption, for the shapes an agent's vault uses: PBKDF2-SHA256 accounts, AES-CBC
//! with HMAC-SHA256 for every value, and RSA-OAEP for an organization's key.

use crate::error::VaultError;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::{hkdf, hmac, pbkdf2};
use std::num::NonZeroU32;
use zeroize::Zeroizing;

/// 32 bytes to encrypt with, then 32 to authenticate with.
pub type Key = Zeroizing<[u8; 64]>;

/// The keys a master password makes, for the iteration count they were made with.
pub struct MasterKeys {
    pub iterations: u32,
    /// What proves the password to the server.
    pub login_hash: Zeroizing<String>,
    /// What opens the account's own key.
    pub stretched: Key,
}

pub fn master_keys(password: &str, email: &str, iterations: u32) -> Option<MasterKeys> {
    let rounds = NonZeroU32::new(iterations)?;
    let email = email.to_lowercase();
    let derive = |rounds, salt: &[u8], secret: &[u8], out: &mut [u8]| {
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, salt, secret, out);
    };
    let mut master = Zeroizing::new([0u8; 32]);
    derive(rounds, email.as_bytes(), password.as_bytes(), &mut *master);
    let mut hash = Zeroizing::new([0u8; 32]);
    derive(NonZeroU32::MIN, password.as_bytes(), &*master, &mut *hash);
    // HKDF's second half only, as Bitwarden stretches it.
    let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, &*master);
    let mut stretched = Zeroizing::new([0u8; 64]);
    let (enc, mac) = stretched.split_at_mut(32);
    for (info, out) in [(b"enc", enc), (b"mac", mac)] {
        let info = [&info[..]];
        let okm = prk.expand(&info, hkdf::HKDF_SHA256).ok()?;
        okm.fill(out).ok()?;
    }
    Some(MasterKeys {
        iterations,
        login_hash: Zeroizing::new(STANDARD.encode(*hash)),
        stretched,
    })
}

fn damaged() -> VaultError {
    VaultError::failed("a value in the vault is damaged, or was encrypted with another key")
}

fn kind_and_rest(value: &str) -> (&str, &str) {
    match value.split_once('.') {
        Some((kind, rest)) if kind.len() == 1 => (kind, rest),
        _ => ("unknown", value),
    }
}

/// Opens a value of the form `2.<iv>|<text>|<mac>`.
pub fn open(value: &str, key: &Key) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let (kind, rest) = kind_and_rest(value);
    if kind != "2" {
        return Err(VaultError::unsupported(format!("values of type {kind}")));
    }
    let parts: Vec<_> = rest.split('|').collect();
    let [iv, text, mac] = parts[..] else {
        return Err(damaged());
    };
    let decode = |part: &str| STANDARD.decode(part).map_err(|_| damaged());
    let (iv, mac) = (decode(iv)?, decode(mac)?);
    let mut text = Zeroizing::new(decode(text)?);
    let (enc, auth) = key.split_at(32);
    let signed = [&iv[..], &text[..]].concat();
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, auth), &signed, &mac).map_err(|_| damaged())?;
    let cipher = cbc::Decryptor::<aes::Aes256>::new_from_slices(enc, &iv).map_err(|_| damaged())?;
    let opened = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut text)
        .map_err(|_| damaged())?;
    Ok(Zeroizing::new(opened.to_vec()))
}

/// Seals a value so [`open`] opens it with the same key.
pub fn seal(value: &[u8], key: &Key) -> Result<String, VaultError> {
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).map_err(|e| VaultError::failed(e.to_string()))?;
    let (enc, auth) = key.split_at(32);
    let cipher = cbc::Encryptor::<aes::Aes256>::new_from_slices(enc, &iv).map_err(|_| damaged())?;
    let text = cipher.encrypt_padded_vec_mut::<Pkcs7>(value);
    let signed = [&iv[..], &text[..]].concat();
    let mac = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, auth), &signed);
    let [iv, text, mac] = [&iv[..], &text[..], mac.as_ref()].map(|part| STANDARD.encode(part));
    Ok(format!("2.{iv}|{text}|{mac}"))
}

/// Opens a value that is itself a key.
pub fn open_key(value: &str, key: &Key) -> Result<Key, VaultError> {
    as_key(&open(value, key)?)
}

fn as_key(bytes: &[u8]) -> Result<Key, VaultError> {
    let key: Result<[u8; 64], _> = bytes.try_into();
    key.map(Zeroizing::new)
        .map_err(|_| VaultError::unsupported(format!("a {}-byte key", bytes.len())))
}

/// An organization's key, wrapped to the account's private key (`private`, PKCS#8 DER).
pub fn unwrap_organization_key(wrapped: &str, private: &[u8]) -> Result<Key, VaultError> {
    use rsa::pkcs8::DecodePrivateKey;
    let (kind, text) = kind_and_rest(wrapped);
    let text = STANDARD.decode(text).map_err(|_| damaged())?;
    let private = rsa::PrivateKey::from_pkcs8_der(private).map_err(|_| damaged())?;
    let key = match kind {
        "4" => private.decrypt(rsa::Oaep::<sha1_oaep::Sha1>::new(), &text),
        "3" => private.decrypt(rsa::Oaep::<rsa::sha2::Sha256>::new(), &text),
        kind => {
            return Err(VaultError::unsupported(format!(
                "organization keys of type {kind}"
            )));
        }
    };
    as_key(&Zeroizing::new(key.map_err(|_| damaged())?))
}

pub fn sha256_hex(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
