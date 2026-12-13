//! Mobile-safe media pipeline. Plugins stage attachments under the host's staging root and
//! pass a stable `attachment:<source>:<id>` handle; the host validates before the model ever
//! sees them and never forwards raw paths or URLs.

use ouro_sense_sdk::AttachmentRef;
use std::path::{Path, PathBuf};

/// Default maximum size (5 MiB) for an image forwarded directly to a vision model.
pub const DEFAULT_MAX_VLM_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MediaPolicy {
    pub staging_root: PathBuf,
    /// Further directories plugins stage under (a sense's own state folder, say). A staged
    /// file is accepted under the staging root or any of these; one that does not exist yet
    /// holds nothing and fails no one.
    pub extra_staging_roots: Vec<PathBuf>,
    pub max_bytes: u64,
    /// Images above this size are kept but not shown to a vision model as-is.
    pub max_vlm_bytes: u64,
    pub allowed_mimes: Vec<String>,
}

impl MediaPolicy {
    pub fn new(staging_root: &Path) -> Self {
        Self {
            staging_root: staging_root.into(),
            extra_staging_roots: Vec::new(),
            max_bytes: 25 * 1024 * 1024,
            max_vlm_bytes: DEFAULT_MAX_VLM_BYTES,
            allowed_mimes: [
                "image/jpeg",
                "image/png",
                "image/gif",
                "image/webp",
                "image/heic",
                "application/pdf",
                "text/plain",
                "audio/mpeg",
                "audio/mp4",
                "audio/wav",
                "video/mp4",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    #[error("attachment handle `{0}` is not `attachment:<source>:<id>`")]
    BadHandle(String),
    #[error("attachment source `{got}` does not match transport `{expected}`")]
    WrongSource { expected: String, got: String },
    #[error("mime type `{0}` is not allowed")]
    MimeNotAllowed(String),
    #[error("attachment is {bytes} bytes, over the {max} byte limit")]
    TooLarge { bytes: u64, max: u64 },
    #[error("attachment path is not under the staging root")]
    OutsideStaging,
    #[error("staged file is missing or unreadable: {0}")]
    Unreadable(String),
    #[error("file content does not match claimed type `{0}`")]
    ContentMismatch(String),
}

/// A validated attachment: `original` is always kept; `vlm_safe` says whether it can go to a
/// vision model unchanged (a normalized variant is the plugin's or a later stage's job).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedMedia {
    pub handle: String,
    pub mime: String,
    pub bytes: u64,
    pub name: Option<String>,
    pub original: PathBuf,
    pub vlm_safe: bool,
}

impl StagedMedia {
    /// What the model reads: the handle and facts, never a path or URL.
    pub fn describe(&self) -> String {
        let name = self.name.as_deref().unwrap_or("unnamed");
        let note = if self.mime.starts_with("image/") && !self.vlm_safe {
            "; not viewable as-is"
        } else {
            ""
        };
        format!(
            "[attachment {} \"{name}\" {} {} bytes{note}]",
            self.handle, self.mime, self.bytes
        )
    }
}

pub fn validate(
    policy: &MediaPolicy,
    transport: &str,
    att: &AttachmentRef,
) -> Result<StagedMedia, MediaError> {
    let mut parts = att.handle.splitn(3, ':');
    let (scheme, source, id) = (parts.next(), parts.next(), parts.next());
    let (Some("attachment"), Some(source), Some(id)) = (scheme, source, id) else {
        return Err(MediaError::BadHandle(att.handle.clone()));
    };
    if source.is_empty() || id.is_empty() || id.contains(char::is_whitespace) {
        return Err(MediaError::BadHandle(att.handle.clone()));
    }
    if source != transport {
        return Err(MediaError::WrongSource {
            expected: transport.into(),
            got: source.into(),
        });
    }
    let mime = att.mime.to_ascii_lowercase();
    if !policy.allowed_mimes.contains(&mime) {
        return Err(MediaError::MimeNotAllowed(mime));
    }
    if att.bytes > policy.max_bytes {
        return Err(MediaError::TooLarge {
            bytes: att.bytes,
            max: policy.max_bytes,
        });
    }
    let path = att.path.as_ref().ok_or(MediaError::OutsideStaging)?;
    let roots: Vec<PathBuf> = std::iter::once(&policy.staging_root)
        .chain(&policy.extra_staging_roots)
        .filter_map(|root| root.canonicalize().ok())
        .collect();
    if roots.is_empty() {
        return Err(MediaError::Unreadable("no staging root exists".into()));
    }
    let real = Path::new(path)
        .canonicalize()
        .map_err(|e| MediaError::Unreadable(e.to_string()))?;
    if !roots.iter().any(|root| real.starts_with(root)) {
        return Err(MediaError::OutsideStaging);
    }
    let meta = std::fs::metadata(&real).map_err(|e| MediaError::Unreadable(e.to_string()))?;
    if !meta.is_file() {
        return Err(MediaError::Unreadable("not a regular file".into()));
    }
    // Trust the file, not the claim.
    if meta.len() > policy.max_bytes {
        return Err(MediaError::TooLarge {
            bytes: meta.len(),
            max: policy.max_bytes,
        });
    }
    let mut head = [0u8; 16];
    let n = {
        use std::io::Read;
        let mut f =
            std::fs::File::open(&real).map_err(|e| MediaError::Unreadable(e.to_string()))?;
        f.read(&mut head)
            .map_err(|e| MediaError::Unreadable(e.to_string()))?
    };
    if !magic_matches(&mime, &head[..n]) {
        return Err(MediaError::ContentMismatch(mime));
    }
    let vlm_safe = matches!(
        mime.as_str(),
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    ) && meta.len() <= policy.max_vlm_bytes;
    Ok(StagedMedia {
        handle: att.handle.clone(),
        mime,
        bytes: meta.len(),
        name: att.name.clone(),
        original: real,
        vlm_safe,
    })
}

pub fn magic_matches(mime: &str, head: &[u8]) -> bool {
    match mime {
        "image/jpeg" => head.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/png" => head.starts_with(&[0x89, b'P', b'N', b'G']),
        "image/gif" => head.starts_with(b"GIF8"),
        "image/webp" => head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP",
        "image/heic" => head.len() >= 12 && &head[4..8] == b"ftyp",
        "application/pdf" => head.starts_with(b"%PDF"),
        // Text, audio and video containers vary too much to sniff here.
        _ => true,
    }
}
