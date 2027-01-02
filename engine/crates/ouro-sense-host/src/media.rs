//! Mobile-safe media pipeline. Plugins stage attachments under the host's staging root and
//! pass a stable `attachment:<source>:<id>` handle; the host checks each one is a staged file
//! whose bytes match its claimed type. Any type arrives: the agent reads what it is and the
//! staged path, so it can open what the model can't see.
//!
//! Going out, [`prepare_outbound`] checks a local file the agent names (absolute or `~/` path, a
//! regular file, readable, not empty, within `max_bytes`) and stages a copy named by its content
//! hash under `<staging_root>/outbound/`, so the sense uploads a file the host vetted and a
//! retried send finds it still there.

use crate::preview::Ffmpeg;
use crate::transcribe::Transcriber;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ouro_arc::not_live_db;
use ouro_core::ContentBlock;
use ouro_sense_sdk::AttachmentRef;
pub use ouro_sense_sdk::media::sniff_mime;
use ouro_sense_sdk::media::{extension_for_mime, mime_for_extension};
use sha2::{Digest, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Default maximum size (5 MiB) for an image forwarded directly to a vision model.
pub const DEFAULT_MAX_VLM_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MediaPolicy {
    pub staging_root: PathBuf,
    /// Further directories plugins stage under (a sense's own state folder, say). A staged
    /// file is accepted under the staging root or any of these; one that does not exist yet
    /// holds nothing and fails no one.
    pub extra_staging_roots: Vec<PathBuf>,
    /// The largest file a send may attach.
    pub max_bytes: u64,
    /// Images above this size are kept but not shown to a vision model as-is.
    pub max_vlm_bytes: u64,
    /// Hears audio and video attachments before the turn; none means they arrive as attachments only.
    pub transcriber: Option<Arc<dyn Transcriber>>,
    /// How long to wait before trying again to get what opening files needs.
    pub set_up_retry: Duration,
    /// Finds what makes pictures of videos and of images a vision model can't take, or says why
    /// not. Asked for each file, so an ffmpeg installed since the start is found.
    pub ffmpeg: fn() -> Result<Ffmpeg, String>,
    /// An older pair can still open videos while the photo decoder downloads.
    pub basic_ffmpeg: Option<fn() -> Result<Ffmpeg, String>>,
    /// Gets a missing ffmpeg; none where there is none to get.
    pub get_ffmpeg: Option<fn() -> Result<(), String>>,
    /// Removes what an unfinished download of ffmpeg left, where no sense brings photos.
    pub clear_ffmpeg: Option<fn()>,
}

/// Whether what arrives on this sense can have files with it. One that isn't known here may, so a
/// new sense that never does belongs in this list.
pub fn brings_files(sense_id: &str) -> bool {
    !matches!(sense_id, "cli" | "events" | "mail" | "voice")
}

impl MediaPolicy {
    pub fn new(staging_root: &Path) -> Self {
        Self {
            staging_root: staging_root.into(),
            extra_staging_roots: Vec::new(),
            max_bytes: 25 * 1024 * 1024,
            max_vlm_bytes: DEFAULT_MAX_VLM_BYTES,
            transcriber: None,
            set_up_retry: crate::transcribe::SET_UP_RETRY,
            ffmpeg: || Err("ffmpeg is not set up".into()),
            basic_ffmpeg: None,
            get_ffmpeg: None,
            clear_ffmpeg: None,
        }
    }

    pub(crate) fn decoder(&self, mime: &str) -> Result<Ffmpeg, String> {
        if !needs_photo_decoder(mime)
            && let Some(basic) = self.basic_ffmpeg
            && let Ok(installed) = basic()
        {
            return Ok(installed);
        }
        (self.ffmpeg)()
    }
}

// The startup probe asks for every preview, not just a particular video's contact sheet.
pub(crate) const ALL_PREVIEWS: &str = "video/*";

pub(crate) fn needs_photo_decoder(mime: &str) -> bool {
    matches!(
        mime,
        ALL_PREVIEWS | "image/heic" | "image/heif" | "image/avif"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    #[error("attachment handle `{0}` is not `attachment:<source>:<id>`")]
    BadHandle(String),
    #[error("attachment source `{got}` does not match transport `{expected}`")]
    WrongSource { expected: String, got: String },
    #[error("attachment is {bytes} bytes, over the {max} byte limit")]
    TooLarge { bytes: u64, max: u64 },
    #[error("attachment path is not under the staging root")]
    OutsideStaging,
    #[error("staged file is missing or unreadable: {0}")]
    Unreadable(String),
    #[error("file content does not match claimed type `{0}`")]
    ContentMismatch(String),
    #[error("the path is not absolute; give the file's full path")]
    NotAbsolute,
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
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedMedia {
    pub handle: String,
    pub mime: String,
    pub bytes: u64,
    pub name: Option<String>,
    pub original: PathBuf,
    pub vlm_safe: bool,
}

impl StagedMedia {
    /// Some file of this type.
    pub(crate) fn of_type(mime: &str) -> Self {
        Self {
            mime: mime.into(),
            ..Self::default()
        }
    }

    /// What the model reads: the handle, the facts and where the file is.
    pub fn describe(&self) -> String {
        let name = self.name.as_deref().unwrap_or("unnamed");
        format!(
            "[attachment {} \"{name}\" {} {} bytes at {}]",
            self.handle,
            self.mime,
            self.bytes,
            self.original.display()
        )
    }

    /// The image itself, as a model is sent it.
    pub fn block(&self) -> Result<ContentBlock, &'static str> {
        let bytes = read_vlm_image_bytes(&self.original, &self.mime, DEFAULT_MAX_VLM_BYTES)?;
        let alt = self.name.clone().unwrap_or_else(|| self.handle.clone());
        Ok(ContentBlock::media(
            format!("data:{};base64,{}", self.mime, STANDARD.encode(bytes)),
            self.mime.clone(),
            Some(alt),
        ))
    }
}

/// Reads an image a model is sent, when its bytes are the type and size they should be.
pub fn read_vlm_image_bytes(
    path: &Path,
    mime: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, &'static str> {
    let meta = std::fs::metadata(path).map_err(|_| "unreadable")?;
    if !meta.is_file() {
        return Err("not_regular_file");
    }
    if meta.len() == 0 {
        return Err("empty");
    }
    if meta.len() > max_bytes {
        return Err("exceeds_max_vlm_bytes");
    }
    let file = std::fs::File::open(path).map_err(|_| "open_failed")?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "read_failed")?;
    if bytes.is_empty() {
        return Err("empty");
    }
    if bytes.len() as u64 > max_bytes {
        return Err("exceeds_max_vlm_bytes");
    }
    if !magic_matches(mime, &bytes) {
        return Err("magic_mismatch");
    }
    Ok(bytes)
}

/// What the model reads for an attachment the host could not use: what it was, where it said
/// it was, and why.
pub fn describe_unused(att: &AttachmentRef, error: &MediaError) -> String {
    let name = att.name.as_deref().unwrap_or("unnamed");
    let at = att.path.as_deref().unwrap_or("no path given");
    format!(
        "[attachment {} \"{name}\" {} {} bytes at {at} could not be used: {error}]",
        att.handle, att.mime, att.bytes
    )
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
    let mut head = [0u8; 16];
    let n = {
        let mut f = not_live_db(&real)
            .and_then(std::fs::File::open)
            .map_err(|e| MediaError::Unreadable(e.to_string()))?;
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
        // Every ISO media file starts `....ftyp`; only an image brand is HEIC.
        "image/heic" => sniff_mime(head) == Some("image/heic"),
        "application/pdf" => head.starts_with(b"%PDF"),
        // Text, audio and video containers vary too much to sniff here.
        _ => true,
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
    /// What a sense knows a file by, from the SHA-256 of its content.
    pub fn handle_of(sha256: &str) -> Option<String> {
        Some(format!("attachment:outbound:{}", sha256.get(..16)?))
    }

    /// The attachment a sense receives: the staged copy, never the agent's original path.
    pub fn attachment_ref(&self) -> AttachmentRef {
        AttachmentRef {
            handle: Self::handle_of(&self.sha256).unwrap_or_default(),
            mime: self.mime.clone(),
            bytes: self.bytes,
            name: Some(self.name.clone()),
            path: Some(self.staged.to_string_lossy().into_owned()),
        }
    }

    /// The same file as if it had been sent to a chat of `transport`.
    pub(crate) fn sent_in(&self, transport: &str) -> AttachmentRef {
        let mut file = self.attachment_ref();
        file.handle = file.handle.replacen("outbound", transport, 1);
        file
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
    file: &OutboundFile,
) -> Result<OutboundMedia, MediaError> {
    let path = file.path.trim();
    let given = match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    };
    let given = given.as_path();
    if !given.is_absolute() {
        return Err(MediaError::NotAbsolute);
    }
    let real = given.canonicalize().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => MediaError::NotFound,
        _ => MediaError::CannotRead(e.kind().to_string()),
    })?;
    not_live_db(&real).map_err(|e| MediaError::CannotRead(e.to_string()))?;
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
    let mime = outbound_mime(file, given, &content);
    let sha256: String = Sha256::digest(&content)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let staged = stage(&outbound_dir(policy), &sha256, &mime, &content)?;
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
/// file's extension, unless the bytes show it isn't that.
fn outbound_mime(file: &OutboundFile, given: &Path, content: &[u8]) -> String {
    if let Some(sniffed) = sniff_mime(content) {
        return sniffed.to_string();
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
        .or_else(|| {
            given
                .extension()
                .and_then(|e| mime_for_extension(&e.to_string_lossy()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "application/octet-stream".into());
    let head = &content[..content.len().min(16)];
    let text_ok =
        mime != "text/plain" || std::str::from_utf8(content).is_ok_and(|t| !t.contains('\0'));
    if magic_matches(&mime, head) && text_ok {
        mime
    } else {
        "application/octet-stream".into()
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
    // An unknown type takes the file's own extension, if it has one.
    let missing = match ext {
        "bin" => given.extension().and_then(|e| e.to_str()),
        known => Some(known),
    };
    let clean = match missing {
        Some(ext) if Path::new(&clean).extension().is_none() => format!("{clean}.{ext}"),
        _ => clean,
    };
    // A name made here comes out the same when it is made again, on another machine.
    if clean.chars().count() > MAX_NAME_CHARS {
        let own_ext = Path::new(&clean)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.chars().count() <= 10)
            .unwrap_or(ext);
        let keep = MAX_NAME_CHARS - own_ext.chars().count() - 1;
        let stem: String = clean.chars().take(keep).collect();
        format!("{stem}.{own_ext}")
    } else {
        clean
    }
}

/// Writes `content` to `<dir>/<hash prefix>.<ext>`.
pub(crate) fn stage(
    dir: &Path,
    sha256: &str,
    mime: &str,
    content: &[u8],
) -> Result<PathBuf, MediaError> {
    use std::io::Write;
    let fail = |e: std::io::Error| MediaError::Staging(e.kind().to_string());
    std::fs::create_dir_all(dir).map_err(fail)?;
    // The agent's shell can write here. A link in place of the folder is refused, the
    // temporary file must be new (so a link planted at its name is never written through),
    // and the copy is always written fresh, its rename replacing whatever sat at its name.
    if !std::fs::symlink_metadata(dir).map_err(fail)?.is_dir() {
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
