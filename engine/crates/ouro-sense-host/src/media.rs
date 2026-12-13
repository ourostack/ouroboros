//! Mobile-safe media pipeline. Plugins stage attachments under the host's staging root and
//! pass a stable `attachment:<source>:<id>` handle; the host validates before the model ever
//! sees them and never forwards raw paths or URLs.
//!
//! Going out, [`prepare_outbound`] checks a local file the agent names (absolute path, inside
//! the [`ReadScope`] the caller allows, a regular file, readable, not empty, within `max_bytes`,
//! a type sniffed from its bytes that the policy allows) and stages a copy named by its content
//! hash under `<staging_root>/outbound/`, so the sense uploads a file the host vetted and a
//! retried send finds it still there.

use ouro_sense_sdk::AttachmentRef;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
    #[error("its type `{mime}` can't be sent; these can: {allowed}")]
    TypeNotSendable { mime: String, allowed: String },
    #[error("the path is not absolute; give the file's full path")]
    NotAbsolute,
    #[error("it is outside the folders this send may read from: {0}")]
    OutsideScope(String),
    #[error("no file is there")]
    NotFound,
    #[error("it is not a regular file")]
    NotAFile,
    #[error("the file is empty")]
    EmptyFile,
    #[error("the file can't be read: {0}")]
    CannotRead(String),
    #[error("the file could not be staged for sending: {0}")]
    Staging(String),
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

/// Where [`prepare_outbound`] may read a file from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadScope {
    /// Any file the process can read.
    Anywhere,
    /// Files under these folders, and media the host staged (its staging roots).
    Within(Vec<PathBuf>),
}

impl ReadScope {
    /// The folder `real` (already canonical) is under, or the refusal naming the folders.
    fn admits(&self, policy: &MediaPolicy, real: &Path) -> Result<(), MediaError> {
        let ReadScope::Within(roots) = self else {
            return Ok(());
        };
        let staged = std::iter::once(&policy.staging_root).chain(&policy.extra_staging_roots);
        let roots: Vec<&PathBuf> = roots.iter().chain(staged).collect();
        if roots
            .iter()
            .filter_map(|r| r.canonicalize().ok())
            .any(|r| real.starts_with(r))
        {
            return Ok(());
        }
        let names: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
        Err(MediaError::OutsideScope(names.join(", ")))
    }
}

/// Why one of a send's files can't go out: the path as the agent gave it, and what is wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("can't attach `{path}`: {error}")]
pub struct AttachmentError {
    pub path: String,
    pub error: MediaError,
}

/// A local file a proactive send attaches, as the agent named it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundFile {
    /// Absolute path to the file.
    pub path: String,
    /// The name the recipient sees; the file's own name when absent.
    pub name: Option<String>,
    /// Used only when the bytes don't show the type.
    pub mime: Option<String>,
}

/// A checked file staged for sending: what the sense uploads and what a receipt reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundMedia {
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    /// SHA-256 of the content, lowercase hex.
    pub sha256: String,
    /// The staged copy under `<staging_root>/outbound/`.
    pub staged: PathBuf,
}

impl OutboundMedia {
    /// The attachment a sense receives: the staged copy, never the agent's original path.
    pub fn attachment_ref(&self) -> AttachmentRef {
        AttachmentRef {
            handle: format!("attachment:outbound:{}", &self.sha256[..16]),
            mime: self.mime.clone(),
            bytes: self.bytes,
            name: Some(self.name.clone()),
            path: Some(self.staged.to_string_lossy().into_owned()),
        }
    }
}

/// Where [`prepare_outbound`] stages copies.
pub fn outbound_dir(policy: &MediaPolicy) -> PathBuf {
    policy.staging_root.join("outbound")
}

/// Longest name a recipient sees for an attachment.
const MAX_NAME_CHARS: usize = 120;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Checks `file` and stages a copy of it for sending (see the module docs).
pub fn prepare_outbound(
    policy: &MediaPolicy,
    scope: &ReadScope,
    file: &OutboundFile,
) -> Result<OutboundMedia, MediaError> {
    let given = Path::new(file.path.trim());
    if !given.is_absolute() {
        return Err(MediaError::NotAbsolute);
    }
    let real = given.canonicalize().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => MediaError::NotFound,
        _ => MediaError::CannotRead(e.kind().to_string()),
    })?;
    scope.admits(policy, &real)?;
    let meta =
        std::fs::metadata(&real).map_err(|e| MediaError::CannotRead(e.kind().to_string()))?;
    if !meta.is_file() {
        return Err(MediaError::NotAFile);
    }
    if meta.len() == 0 {
        return Err(MediaError::EmptyFile);
    }
    if meta.len() > policy.max_bytes {
        return Err(MediaError::TooLarge {
            bytes: meta.len(),
            max: policy.max_bytes,
        });
    }
    let content = std::fs::read(&real).map_err(|e| MediaError::CannotRead(e.kind().to_string()))?;
    let bytes = content.len() as u64;
    if bytes == 0 {
        return Err(MediaError::EmptyFile);
    }
    if bytes > policy.max_bytes {
        return Err(MediaError::TooLarge {
            bytes,
            max: policy.max_bytes,
        });
    }
    let mime = outbound_mime(file, given, &content)?;
    if !policy.allowed_mimes.contains(&mime) {
        return Err(MediaError::TypeNotSendable {
            mime,
            allowed: policy.allowed_mimes.join(", "),
        });
    }
    let sha256: String = Sha256::digest(&content)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let staged = stage(policy, &sha256, &mime, &content)?;
    Ok(OutboundMedia {
        name: outbound_name(file, given, &mime),
        mime,
        bytes,
        sha256,
        staged,
    })
}

/// Whether `m` is a copy [`prepare_outbound`] staged under `policy` that still holds its bytes.
pub fn check_staged(policy: &MediaPolicy, m: &OutboundMedia) -> Result<(), MediaError> {
    let dir = outbound_dir(policy)
        .canonicalize()
        .map_err(|_| MediaError::OutsideStaging)?;
    let real = m
        .staged
        .canonicalize()
        .map_err(|e| MediaError::Unreadable(e.kind().to_string()))?;
    if !real.starts_with(&dir) {
        return Err(MediaError::OutsideStaging);
    }
    // The copy's own entry, unfollowed: a link left in its place, or a second name for some
    // other file, is not the copy that was staged.
    let meta = std::fs::symlink_metadata(&m.staged)
        .map_err(|e| MediaError::Unreadable(e.kind().to_string()))?;
    if !meta.is_file() || meta.len() != m.bytes || !single_name(&meta) {
        return Err(MediaError::Unreadable("the staged copy changed".into()));
    }
    Ok(())
}

#[cfg(unix)]
fn single_name(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() == 1
}

#[cfg(not(unix))]
fn single_name(_: &std::fs::Metadata) -> bool {
    true
}

/// The type of an outbound file: sniffed from its bytes, else the agent's claim or the
/// file's extension, checked against the bytes where the type has a signature.
fn outbound_mime(file: &OutboundFile, given: &Path, content: &[u8]) -> Result<String, MediaError> {
    if let Some(sniffed) = sniff_mime(content) {
        return Ok(sniffed.to_string());
    }
    let claimed = file
        .mime
        .as_deref()
        .map(|m| {
            m.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .map(|m| {
            if m == "image/jpg" {
                "image/jpeg".into()
            } else {
                m
            }
        })
        .filter(|m| !m.is_empty() && m != "application/octet-stream");
    let mime = claimed
        .or_else(|| mime_for_extension(given).map(str::to_string))
        .unwrap_or_else(|| "application/octet-stream".into());
    let head = &content[..content.len().min(16)];
    let text_ok =
        mime != "text/plain" || std::str::from_utf8(content).is_ok_and(|t| !t.contains('\0'));
    if !magic_matches(&mime, head) || !text_ok {
        return Err(MediaError::ContentMismatch(mime));
    }
    Ok(mime)
}

/// The type a file's first bytes show, for the formats senses send.
pub fn sniff_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" {
        match &head[8..12] {
            b"WEBP" => return Some("image/webp"),
            b"WAVE" => return Some("audio/wav"),
            _ => {}
        }
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return match &head[8..12] {
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" => Some("image/heic"),
            b"M4A " => Some("audio/mp4"),
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"M4V " => Some("video/mp4"),
            _ => None,
        };
    }
    if head.starts_with(b"ID3") {
        return Some("audio/mpeg");
    }
    None
}

fn mime_for_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" | "m4v" => "video/mp4",
        _ => return None,
    })
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/wav" => "wav",
        "video/mp4" => "mp4",
        _ => "bin",
    }
}

/// The name a recipient sees: the agent's, else the file's own; no path separators, quotes or
/// control characters, at most [`MAX_NAME_CHARS`], and an extension matching its type when it
/// has none.
fn outbound_name(file: &OutboundFile, given: &Path, mime: &str) -> String {
    let raw = file
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| {
            given
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '"'))
        .collect::<String>()
        .trim()
        .to_string();
    let ext = extension_for_mime(mime);
    if clean.is_empty() {
        return format!("attachment.{ext}");
    }
    let clean = if clean.chars().count() > MAX_NAME_CHARS {
        let own_ext = Path::new(&clean)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.chars().count() <= 10)
            .unwrap_or("")
            .to_string();
        let keep = MAX_NAME_CHARS - own_ext.chars().count() - 1;
        let stem: String = clean.chars().take(keep).collect();
        if own_ext.is_empty() {
            stem
        } else {
            format!("{stem}.{own_ext}")
        }
    } else {
        clean
    };
    if Path::new(&clean).extension().is_none() {
        format!("{clean}.{ext}")
    } else {
        clean
    }
}

/// Writes `content` to `<outbound dir>/<hash prefix>.<ext>` unless an equal copy is there.
fn stage(
    policy: &MediaPolicy,
    sha256: &str,
    mime: &str,
    content: &[u8],
) -> Result<PathBuf, MediaError> {
    use std::io::Write;
    let fail = |e: std::io::Error| MediaError::Staging(e.kind().to_string());
    let dir = outbound_dir(policy);
    std::fs::create_dir_all(&dir).map_err(fail)?;
    // The agent's shell can write here. A link in place of the folder is refused, the
    // temporary file must be new (so a link planted at its name is never written through),
    // and the copy is always written fresh, its rename replacing whatever sat at its name.
    if !std::fs::symlink_metadata(&dir).map_err(fail)?.is_dir() {
        return Err(MediaError::Staging("the staging folder is a link".into()));
    }
    let path = dir.join(format!("{}.{}", &sha256[..16], extension_for_mime(mime)));
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}-{}-{seq}.tmp",
        &sha256[..16],
        std::process::id()
    ));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(fail)?;
    let written = out.write_all(content);
    drop(out);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(path)
}
