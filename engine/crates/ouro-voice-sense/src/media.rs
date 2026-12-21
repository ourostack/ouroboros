//! Strict path-confined, token-authenticated audio artifact serving (`handle_audio`): every path
//! is confined canonically under `<root_dir>/<call_id>/<file_name>`, extensions are limited to
//! an audio allowlist (never `.json`), symlinks escaping the allowed directory are rejected, and
//! each request needs a constant-time per-call HMAC-SHA256 artifact token.

use crate::auth::{ct_eq, hmac_sha256, is_safe_voice_id};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const ALLOWED_AUDIO_EXTENSIONS: &[(&str, &str)] = &[
    ("wav", "audio/wav"),
    ("ulaw", "audio/basic"),
    ("mulaw", "audio/basic"),
    ("pcm", "audio/L16"),
    ("mp3", "audio/mpeg"),
    ("ogg", "audio/ogg"),
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    #[error("audio payload exceeds {0} bytes")]
    TooLarge(usize),
    #[error("unsafe path segment or traversal attempt")]
    PathTraversal,
    #[error("unsupported audio file extension")]
    ForbiddenExtension,
    #[error("audio artifact access denied")]
    Unauthorized,
    #[error("audio artifact not found")]
    NotFound,
}

/// Token claims authenticating one audio artifact GET request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioArtifactClaims {
    pub call_id: String,
    pub file_name: String,
    pub expires_at_ms: u64,
}

/// Mints a per-artifact constant-time HMAC-SHA256 bearer/query token.
pub fn mint_audio_token(secret: &[u8], claims: &AudioArtifactClaims) -> Result<String, MediaError> {
    if secret.is_empty() {
        return Err(MediaError::Unauthorized);
    }
    validate_artifact_segments(&claims.call_id, &claims.file_name)?;
    let raw = serde_json::to_vec(claims).map_err(|_| MediaError::Unauthorized)?;
    let encoded = URL_SAFE_NO_PAD.encode(raw);
    let mac = hmac_sha256(secret, encoded.as_bytes());
    Ok(format!("{encoded}.{}", URL_SAFE_NO_PAD.encode(mac)))
}

pub fn verify_audio_token(
    secret: &[u8],
    token: &str,
    call_id: &str,
    file_name: &str,
    now_ms: u64,
) -> Result<(), MediaError> {
    if secret.is_empty() {
        return Err(MediaError::Unauthorized);
    }
    let (encoded, sig_b64) = token.split_once('.').ok_or(MediaError::Unauthorized)?;
    if sig_b64.contains('.') {
        return Err(MediaError::Unauthorized);
    }
    let got = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| MediaError::Unauthorized)?;
    let expected = hmac_sha256(secret, encoded.as_bytes());
    if !ct_eq(&got, &expected) {
        return Err(MediaError::Unauthorized);
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| MediaError::Unauthorized)?;
    let claims: AudioArtifactClaims =
        serde_json::from_slice(&raw).map_err(|_| MediaError::Unauthorized)?;
    if claims.expires_at_ms <= now_ms || claims.call_id != call_id || claims.file_name != file_name
    {
        return Err(MediaError::Unauthorized);
    }
    Ok(())
}

/// Validates that `call_id` and `file_name` are strictly safe single segments and that
/// `file_name` carries an allowlisted audio extension (never `.json` or arbitrary files).
pub fn validate_artifact_segments(
    call_id: &str,
    file_name: &str,
) -> Result<&'static str, MediaError> {
    if !is_safe_voice_id(call_id) || !is_safe_voice_id(file_name) {
        return Err(MediaError::PathTraversal);
    }
    if call_id.contains("..") || file_name.contains("..") {
        return Err(MediaError::PathTraversal);
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or(MediaError::ForbiddenExtension)?;
    ALLOWED_AUDIO_EXTENSIONS
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, mime)| *mime)
        .ok_or(MediaError::ForbiddenExtension)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedAudio {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub canonical_path: PathBuf,
}

/// Strictly path-confined, token-authenticated audio artifact reader (`handleAudio` hardened
/// replacement). Refuses traversal, symlinks escaping `root_dir/<call_id>`, non-audio files
/// (such as `outbound/<id>.json`), and missing/invalid/expired tokens.
pub fn handle_audio(
    root_dir: &Path,
    call_id: &str,
    file_name: &str,
    token: &str,
    secret: &[u8],
    now_ms: u64,
    max_bytes: usize,
) -> Result<ServedAudio, MediaError> {
    let content_type = validate_artifact_segments(call_id, file_name)?;
    verify_audio_token(secret, token, call_id, file_name, now_ms)?;

    let canonical_root = std::fs::canonicalize(root_dir).map_err(|_| MediaError::NotFound)?;
    let call_dir = canonical_root.join(call_id);
    let canonical_call_dir = std::fs::canonicalize(&call_dir).map_err(|_| MediaError::NotFound)?;
    if !canonical_call_dir.starts_with(&canonical_root) {
        return Err(MediaError::PathTraversal);
    }
    let candidate = canonical_call_dir.join(file_name);
    let canonical_file = std::fs::canonicalize(&candidate).map_err(|_| MediaError::NotFound)?;
    if !canonical_file.starts_with(&canonical_call_dir) {
        return Err(MediaError::PathTraversal);
    }
    let meta = std::fs::metadata(&canonical_file).map_err(|_| MediaError::NotFound)?;
    if !meta.is_file() {
        return Err(MediaError::NotFound);
    }
    if meta.len() > max_bytes as u64 {
        return Err(MediaError::TooLarge(max_bytes));
    }
    let bytes = std::fs::read(&canonical_file).map_err(|_| MediaError::NotFound)?;
    if bytes.len() > max_bytes {
        return Err(MediaError::TooLarge(max_bytes));
    }
    Ok(ServedAudio {
        bytes,
        content_type,
        canonical_path: canonical_file,
    })
}
