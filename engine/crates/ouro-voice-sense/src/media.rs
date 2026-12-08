//! SSRF-safe audio URL fetching (`read_url_audio`) and strict path-confined, token-authenticated
//! audio artifact serving (`handle_audio`).
//!
//! Closes both open voice media security defects:
//! - `read_url_audio`: enforces strict timeouts, disables redirects, caps size, and blocks
//!   loopback, private RFC1918, link-local/cloud-metadata, CGNAT, multicast, unspecified, and
//!   IPv4-mapped IPv6 targets.
//! - `handle_audio`: confines every path canonically under `<root_dir>/<call_id>/<file_name>`,
//!   restricts extensions to an audio allowlist (never `.json`), rejects symlinks escaping the
//!   allowed directory, and requires a constant-time per-call HMAC-SHA256 artifact token.

use crate::auth::{ct_eq, hmac_sha256, is_safe_voice_id};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

pub const DEFAULT_MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_FETCH_TIMEOUT_MS: u64 = 5_000;

const ALLOWED_AUDIO_EXTENSIONS: &[(&str, &str)] = &[
    ("wav", "audio/wav"),
    ("ulaw", "audio/basic"),
    ("mulaw", "audio/basic"),
    ("pcm", "audio/L16"),
    ("mp3", "audio/mpeg"),
    ("ogg", "audio/ogg"),
];

#[derive(Debug, Clone)]
pub struct UrlAudioPolicy {
    pub timeout: Duration,
    pub max_bytes: usize,
    /// Only enabled in local tests; production always blocks loopback and plain HTTP.
    pub allow_loopback_http: bool,
}

impl Default for UrlAudioPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(DEFAULT_FETCH_TIMEOUT_MS),
            max_bytes: DEFAULT_MAX_AUDIO_BYTES,
            allow_loopback_http: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    #[error("invalid audio URL: {0}")]
    InvalidUrl(String),
    #[error("audio URL scheme `{0}` is not permitted")]
    ForbiddenScheme(String),
    #[error("audio URL resolves to forbidden address {0}")]
    ForbiddenIp(String),
    #[error("audio URL could not be resolved: {0}")]
    ResolutionFailed(String),
    #[error("audio fetch failed: {0}")]
    FetchFailed(String),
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

/// Returns `true` for any IP address that must never be reached by `read_url_audio`:
/// loopback, RFC1918 private, link-local (including cloud metadata `169.254.169.254`),
/// CGNAT `100.64.0.0/10`, unspecified, broadcast, multicast, benchmark/doc, unique-local IPv6,
/// and IPv4-mapped IPv6 addresses pointing at any of the above.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // Shared / CGNAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        // "This network" 0.0.0.0/8
        || o[0] == 0
        // Benchmarking 198.18.0.0/15
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // Reserved 240.0.0.0/4
        || o[0] >= 240
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique-local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Site-local (deprecated) fec0::/10
        || (segs[0] & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
}

/// Validates URL scheme, host, and resolved IP addresses against SSRF policy.
pub fn validate_audio_url(raw_url: &str, policy: &UrlAudioPolicy) -> Result<Url, MediaError> {
    validate_audio_url_with_addrs(raw_url, policy).map(|(url, _)| url)
}

fn validate_audio_url_with_addrs(
    raw_url: &str,
    policy: &UrlAudioPolicy,
) -> Result<(Url, Vec<std::net::SocketAddr>), MediaError> {
    let parsed = Url::parse(raw_url.trim()).map_err(|e| MediaError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "https" => {}
        "http" if policy.allow_loopback_http => {}
        other => return Err(MediaError::ForbiddenScheme(other.into())),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MediaError::InvalidUrl(
            "embedded URL credentials forbidden".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| MediaError::InvalidUrl("URL has no host".into()))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| MediaError::InvalidUrl("URL has no port".into()))?;

    let lowered = host.to_ascii_lowercase();
    if !policy.allow_loopback_http
        && (lowered == "localhost"
            || lowered.ends_with(".localhost")
            || lowered == "metadata.google.internal"
            || lowered.ends_with(".internal"))
    {
        return Err(MediaError::ForbiddenIp(host.into()));
    }

    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if !allowed_ip(ip, policy) {
            return Err(MediaError::ForbiddenIp(ip.to_string()));
        }
        return Ok((parsed, vec![std::net::SocketAddr::new(ip, port)]));
    }

    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| MediaError::ResolutionFailed(e.to_string()))?
        .collect();
    if addrs.is_empty() {
        return Err(MediaError::ResolutionFailed("no addresses returned".into()));
    }
    for addr in &addrs {
        if !allowed_ip(addr.ip(), policy) {
            return Err(MediaError::ForbiddenIp(addr.ip().to_string()));
        }
    }
    Ok((parsed, addrs))
}

struct PinnedResolver {
    addrs: Vec<std::net::SocketAddr>,
}

impl ureq::Resolver for PinnedResolver {
    fn resolve(&self, _netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
        Ok(self.addrs.clone())
    }
}

fn allowed_ip(ip: IpAddr, policy: &UrlAudioPolicy) -> bool {
    if policy.allow_loopback_http && ip.is_loopback() {
        return true;
    }
    !is_forbidden_ip(ip)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedAudio {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Fetches remote audio bytes with SSRF IP blocking, pinned DNS resolution (preventing
/// DNS rebinding TOCTOU), strict connect/read timeouts, zero redirects, and hard size limits.
pub fn read_url_audio(raw_url: &str, policy: &UrlAudioPolicy) -> Result<FetchedAudio, MediaError> {
    let (url, pinned_addrs) = validate_audio_url_with_addrs(raw_url, policy)?;
    let agent = ureq::AgentBuilder::new()
        .resolver(PinnedResolver {
            addrs: pinned_addrs,
        })
        .timeout_connect(policy.timeout)
        .timeout_read(policy.timeout)
        .timeout(policy.timeout)
        .redirects(0)
        .build();
    let resp = agent
        .get(url.as_str())
        .call()
        .map_err(|e| MediaError::FetchFailed(e.to_string()))?;
    if resp.status() < 200 || resp.status() >= 300 {
        return Err(MediaError::FetchFailed(format!("HTTP {}", resp.status())));
    }
    if let Some(len_str) = resp.header("content-length")
        && let Ok(len) = len_str.trim().parse::<usize>()
        && len > policy.max_bytes
    {
        return Err(MediaError::TooLarge(policy.max_bytes));
    }
    let content_type = resp
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();
    let mut bytes = Vec::new();
    let limit = (policy.max_bytes as u64).saturating_add(1);
    resp.into_reader()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| MediaError::FetchFailed(e.to_string()))?;
    if bytes.len() > policy.max_bytes {
        return Err(MediaError::TooLarge(policy.max_bytes));
    }
    Ok(FetchedAudio {
        bytes,
        content_type,
    })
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
