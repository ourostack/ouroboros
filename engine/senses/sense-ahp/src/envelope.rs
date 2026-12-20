//! Prompt intake: peer-envelope parsing, attachment staging and the AHP message to Sense
//! Protocol inbound mapping.

use ahp_types::state::{Message, MessageAttachment, MessageEmbeddedResourceAttachment};
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The `transport_meta.mode` that asks the host to steer the turn already running in the
/// conversation with this message, instead of queuing it as a turn of its own. It is the
/// host's contract (`ouro_sense_host::steer::STEER_MODE`), so it must not change on its own.
pub const STEER_MODE: &str = "steer";
/// The `transport_meta.mode` that keeps a message out of the running turn: the host steers
/// with a follow-up that sets no mode, so every prompt that is not steering says so. It is the
/// host's contract (`ouro_sense_host::steer::QUEUE_MODE`), so it must not change on its own.
pub const QUEUE_MODE: &str = "queue";
/// The largest attachment staged, in bytes: the host's default media limit.
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
/// How many attachments of one message are staged; the rest are noted as not forwarded.
pub const MAX_ATTACHMENTS: usize = 10;
/// The types staged: the ones the host's default media policy accepts.
const ALLOWED_MIMES: &[&str] = &[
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
];
/// Types whose first bytes say what they are; the host checks these too.
const SNIFFED_MIMES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/heic",
    "application/pdf",
];
/// ISO media brands of HEIC/HEIF images. Other `ftyp` files (MP4, M4A, MOV, AVIF) are not
/// images the host can show as HEIC.
const HEIC_BRANDS: &[&[u8]] = &[
    b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
];
/// Standard base64, with or without padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The Copilot app puts the model-facing text, including peer envelopes, under this `_meta` key.
pub const MODEL_TEXT_META_KEY: &str = "copilot.modelText";
const OPEN: &str = "<cross_session_message";
const CLOSE: &str = "</cross_session_message>";

const SESSION_ID_KEYS: &[&str] = &[
    "sender_session_id",
    "from_session_id",
    "session_id",
    "from_session",
    "sender",
    "from",
];
const TITLE_KEYS: &[&str] = &[
    "sender_title",
    "from_title",
    "session_title",
    "title",
    "from_name",
];

/// A `<cross_session_message ...>body</cross_session_message>` another session sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerEnvelope {
    pub body: String,
    pub attributes: BTreeMap<String, String>,
    pub sender_session_id: Option<String>,
    pub sender_title: Option<String>,
}

/// The prompt text to give the host plus the peer attribution, when there was an envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanPrompt {
    pub text: String,
    pub peer: Option<PeerEnvelope>,
}

/// Parses the first well-formed envelope in `model_text`; `None` when there is none.
pub fn parse_peer_envelope(model_text: &str) -> Option<PeerEnvelope> {
    let start = model_text.find(OPEN)?;
    let after_name = &model_text[start + OPEN.len()..];
    if !after_name.starts_with(|c: char| c.is_whitespace() || c == '>') {
        return None;
    }
    let (attributes, rest) = parse_attributes(after_name)?;
    let end = rest.find(CLOSE)?;
    let body = rest[..end].trim().to_string();
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| attributes.get(*k).filter(|v| !v.is_empty()).cloned())
    };
    Some(PeerEnvelope {
        sender_session_id: first(SESSION_ID_KEYS),
        sender_title: first(TITLE_KEYS),
        body,
        attributes,
    })
}

/// Reads `name="value"` pairs up to the closing `>`; returns them and the text after it.
fn parse_attributes(input: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut attrs = BTreeMap::new();
    let mut rest = input;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('>') {
            return Some((attrs, after));
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        if key.is_empty() || key.contains(|c: char| c.is_whitespace() || c == '>') {
            return None;
        }
        let value_part = rest[eq + 1..].trim_start();
        let quote = value_part
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''))?;
        let inner = &value_part[1..];
        let close = inner.find(quote)?;
        attrs.insert(key.to_string(), unescape(&inner[..close]));
        rest = &inner[close + 1..];
    }
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Strips a peer envelope out of `message._meta["copilot.modelText"]` when present; otherwise
/// the visible `message.text` is the prompt.
pub fn clean_prompt(message: &Message) -> CleanPrompt {
    let peer = message
        .meta
        .as_ref()
        .and_then(|m| m.get(MODEL_TEXT_META_KEY))
        .and_then(Value::as_str)
        .and_then(parse_peer_envelope);
    match peer {
        Some(env) => CleanPrompt {
            text: env.body.clone(),
            peer: Some(env),
        },
        None => CleanPrompt {
            text: message.text.clone(),
            peer: None,
        },
    }
}

/// Where a prompt came from, for the idempotency key and transport metadata.
pub struct PromptSource<'a> {
    pub chat: &'a str,
    pub client_id: &'a str,
    pub client_seq: Option<i64>,
    /// Stable id of the turn or pending message; with the channel it keys idempotency.
    pub item_id: &'a str,
    pub pending: bool,
    /// A steering message sent while the chat's turn runs: the inbound asks the host to add it
    /// to that turn ([`STEER_MODE`]). The host still runs it as its own turn when it cannot
    /// steer, for example when it carries an attachment or the turn is already ending. Any
    /// other prompt is marked [`QUEUE_MODE`], since the client chose to queue it.
    pub steer: bool,
    pub sent_at: u64,
}

/// Builds the Sense Protocol inbound for one accepted prompt. Sender identity is only
/// `transport` and `sender_external_id`; peer attribution rides along as evidence in
/// `transport_meta`. The prompt's words come first; each attachment that was not forwarded
/// adds a line saying so, and staged ones travel as `attachments` without their data.
pub fn inbound_for(
    source: &PromptSource<'_>,
    message: &Message,
    attachments: &Attachments,
) -> InboundParams {
    let prompt = clean_prompt(message);
    let key = if source.pending {
        format!("ahp:{}:pending:{}", source.chat, source.item_id)
    } else {
        format!("ahp:{}:{}", source.chat, source.item_id)
    };
    let mut ahp = json!({
        "channel": source.chat,
        "client_id": source.client_id,
        "item_id": source.item_id,
    });
    if let Some(obj) = ahp.as_object_mut() {
        if let Some(seq) = source.client_seq {
            obj.insert("client_seq".into(), json!(seq));
        }
        if let Ok(origin) = serde_json::to_value(&message.origin.kind) {
            obj.insert("message_origin".into(), origin);
        }
        if !attachments.summary.is_empty() {
            obj.insert(
                "attachments".into(),
                Value::Array(attachments.summary.clone()),
            );
        }
        if let Some(peer) = &prompt.peer {
            obj.insert(
                "peer".into(),
                json!({
                    "sender_session_id": peer.sender_session_id,
                    "sender_title": peer.sender_title,
                    "attributes": peer.attributes,
                }),
            );
        }
    }
    let mut meta = json!({ "ahp": ahp });
    if let Some(obj) = meta.as_object_mut() {
        let mode = if source.steer { STEER_MODE } else { QUEUE_MODE };
        obj.insert("mode".into(), json!(mode));
        if !attachments.skipped.is_empty() {
            let errors = attachments
                .skipped
                .iter()
                .map(|s| json!({"name": s.label, "type": s.kind, "reason": s.reason}))
                .collect();
            obj.insert("attachment_errors".into(), Value::Array(errors));
        }
    }
    let mut content_blocks = Vec::new();
    if !prompt.text.trim().is_empty() {
        content_blocks.push(ContentBlock::Text { text: prompt.text });
    }
    content_blocks.extend(
        attachments
            .notes()
            .into_iter()
            .map(|text| ContentBlock::Text { text }),
    );
    InboundParams {
        idempotency_key: key,
        transport: crate::TRANSPORT.into(),
        conversation_id: source.chat.into(),
        thread_id: None,
        sender_external_id: source.client_id.into(),
        sent_at: source.sent_at,
        content_blocks,
        attachments: attachments.refs.clone(),
        transport_meta: meta,
    }
}

/// A message's attachments once staged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attachments {
    /// The staged files, in the message's order, as the host receives them.
    pub refs: Vec<AttachmentRef>,
    /// Every attachment without its data (type, label, content type, link, and the handle it
    /// was staged as), for `transport_meta`.
    pub summary: Vec<Value>,
    /// The attachments that were not forwarded, and why.
    pub skipped: Vec<Skipped>,
}

/// An attachment that was not forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// Its label, or its type when it has none.
    pub label: String,
    /// Its AHP attachment type, such as `resource`.
    pub kind: String,
    pub reason: String,
}

impl Attachments {
    /// What the model reads about each attachment that was not forwarded, so it knows the
    /// person attached something it cannot see.
    pub fn notes(&self) -> Vec<String> {
        self.skipped
            .iter()
            .map(|s| format!("[attachment \"{}\" not forwarded: {}]", s.label, s.reason))
            .collect()
    }

    /// Why a prompt with no words is refused: none of its attachments could be forwarded.
    pub fn refusal(&self) -> String {
        if self.skipped.is_empty() {
            return "the prompt is empty".into();
        }
        let why: Vec<String> = self
            .skipped
            .iter()
            .map(|s| format!("\"{}\" {}", s.label, s.reason))
            .collect();
        format!(
            "the prompt has no text and none of its attachments can be used: {}",
            why.join("; ")
        )
    }
}

/// Stages the files a prompt carries inline (`embeddedResource` attachments) in a folder the
/// host reads media from, so the host can check them and hand images to the model. Each file
/// is named by its content hash plus its cleaned label and is written whole (to a temporary
/// file first), and its handle is `attachment:ahp:<hash>`. A file's type comes from its first
/// bytes, else its declared type, else its label's extension, as sense-imessage resolves it;
/// a declared image or PDF type its bytes contradict is refused, and so is any type the host
/// does not accept. Links (`resource`) and other kinds are not fetched.
#[derive(Debug, Clone)]
pub struct Stager {
    /// Where files are staged; `None` stages nothing.
    pub dir: Option<PathBuf>,
    pub max_bytes: u64,
    pub max_count: usize,
}

impl Stager {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            max_bytes: MAX_ATTACHMENT_BYTES,
            max_count: MAX_ATTACHMENTS,
        }
    }

    /// Stages what `message` carries. Never fails as a whole: each attachment that cannot be
    /// staged is listed in [`Attachments::skipped`].
    pub fn stage(&self, message: &Message) -> Attachments {
        let mut out = Attachments::default();
        for (i, att) in message.attachments.iter().flatten().enumerate() {
            let mut summary = summarize(att);
            let staged = match att {
                _ if i >= self.max_count => Err(format!(
                    "only the first {} attachments of a message are forwarded",
                    self.max_count
                )),
                MessageAttachment::EmbeddedResource(e) => self.stage_one(e),
                MessageAttachment::Resource(_) => {
                    Err("attachments sent as links are not fetched".into())
                }
                _ => Err("this kind of attachment is not forwarded".into()),
            };
            match staged {
                Ok(r) => {
                    if let Some(obj) = summary.as_object_mut() {
                        obj.insert("handle".into(), json!(r.handle));
                    }
                    out.refs.push(r);
                }
                Err(reason) => {
                    let kind = summary["type"].as_str().unwrap_or("unknown").to_string();
                    let label = summary["label"]
                        .as_str()
                        .and_then(display_name)
                        .unwrap_or_else(|| kind.clone());
                    out.skipped.push(Skipped {
                        label,
                        kind,
                        reason,
                    });
                }
            }
            out.summary.push(summary);
        }
        out
    }

    fn stage_one(&self, e: &MessageEmbeddedResourceAttachment) -> Result<AttachmentRef, String> {
        let Some(dir) = &self.dir else {
            return Err("this sense has no staging folder (start it with --staging-dir)".into());
        };
        let data: Cow<'_, str> = if e.data.bytes().any(|b| b.is_ascii_whitespace()) {
            Cow::Owned(e.data.split_ascii_whitespace().collect())
        } else {
            Cow::Borrowed(&e.data)
        };
        // Refuse before decoding what cannot fit: four base64 characters carry three bytes.
        let at_least = u64::try_from(data.len() / 4 * 3)
            .unwrap_or(u64::MAX)
            .saturating_sub(2);
        if at_least > self.max_bytes {
            return Err(too_large(self.max_bytes));
        }
        let bytes = BASE64
            .decode(data.as_bytes())
            .map_err(|_| "its data is not valid base64".to_string())?;
        if bytes.is_empty() {
            return Err("it is empty".into());
        }
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > self.max_bytes {
            return Err(too_large(self.max_bytes));
        }
        let mime = resolve_mime(&e.content_type, &e.label, &bytes)?;
        let hash: String = Sha256::digest(&bytes)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        let path = write_staged(dir, &file_name(&hash, &e.label, &mime), &bytes)
            .map_err(|e| format!("it could not be staged: {e}"))?;
        Ok(AttachmentRef {
            handle: format!("attachment:{}:{hash}", crate::TRANSPORT),
            mime,
            bytes: size,
            name: display_name(&e.label),
            path: Some(path.to_string_lossy().into_owned()),
        })
    }
}

fn too_large(max: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if max >= MIB && max.is_multiple_of(MIB) {
        format!("it is larger than the {} MiB limit", max / MIB)
    } else {
        format!("it is larger than the {max}-byte limit")
    }
}

/// The attachment without its data: what it was, not what it carried.
fn summarize(att: &MessageAttachment) -> Value {
    const KEPT: &[&str] = &[
        "type",
        "label",
        "contentType",
        "displayKind",
        "uri",
        "sizeHint",
    ];
    let full = serde_json::to_value(att).unwrap_or(Value::Null);
    let kept: serde_json::Map<String, Value> = full
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| KEPT.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Value::Object(kept)
}

/// The label as the model reads it: one line, no quotes, at most 120 characters.
fn display_name(label: &str) -> Option<String> {
    let flat: String = label
        .chars()
        .map(|c| if c.is_control() || c == '"' { ' ' } else { c })
        .collect();
    let name: String = flat
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    (!name.is_empty()).then_some(name)
}

fn resolve_mime(declared: &str, label: &str, bytes: &[u8]) -> Result<String, String> {
    let mime = match sniff(bytes) {
        Some(found) => found.to_string(),
        None => {
            let declared = normalize_mime(declared);
            let claimed = if declared.is_empty() || declared == "application/octet-stream" {
                mime_for_extension(label).to_string()
            } else {
                declared
            };
            if SNIFFED_MIMES.contains(&claimed.as_str()) {
                return Err(format!("its content is not the {claimed} it claims to be"));
            }
            claimed
        }
    };
    if ALLOWED_MIMES.contains(&mime.as_str()) {
        Ok(mime)
    } else {
        Err(format!("its type {mime} is not supported"))
    }
}

fn normalize_mime(declared: &str) -> String {
    let mime = declared
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime == "image/jpg" {
        "image/jpeg".into()
    } else {
        mime
    }
}

/// The type the first bytes show, for the types that have a signature.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && HEIC_BRANDS.contains(&&bytes[8..12]) {
        Some("image/heic")
    } else if bytes.starts_with(b"%PDF") {
        Some("application/pdf")
    } else {
        None
    }
}

fn mime_for_extension(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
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

/// `<hash>-<label>`, keeping only ASCII letters, digits, `.`, `-` and `_` of the label (at most
/// 64) and ending in the type's extension; `<hash>.<ext>` when nothing of the label is left.
fn file_name(hash: &str, label: &str, mime: &str) -> String {
    let kept: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect();
    let clean = kept.trim_matches('.');
    let ext = extension_for_mime(mime);
    if clean.is_empty() {
        format!("{hash}.{ext}")
    } else if mime_for_extension(clean) == mime {
        format!("{hash}-{clean}")
    } else {
        format!("{hash}-{clean}.{ext}")
    }
}

/// Writes `bytes` as `dir/name`, readable by this user only, through a temporary file so a
/// reader never sees part of it. A file already there has the same content (the name carries
/// its hash), so it is kept. Returns the absolute path, which the host resolves on its own.
fn write_staged(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    create_private_dir(dir)?;
    let dir = dir.canonicalize()?;
    let path = dir.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64) {
        return Ok(path);
    }
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = open_private(&temp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&temp, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    Ok(path)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use ahp_types::state::{MessageKind, MessageOrigin};

    /// A valid 1x1 PNG.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x90,
        0xcf, 0xdf, 0xf2, 0x1f, 0x00, 0x04, 0x35, 0x02, 0x42, 0x7d, 0x4c, 0x97, 0xdb, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn embedded(label: &str, content_type: &str, bytes: &[u8]) -> MessageAttachment {
        serde_json::from_value(json!({
            "type": "embeddedResource",
            "label": label,
            "contentType": content_type,
            "displayKind": "image",
            "data": BASE64.encode(bytes),
        }))
        .unwrap()
    }

    fn with_attachments(text: &str, attachments: Vec<MessageAttachment>) -> Message {
        let mut m = message(text, None);
        m.attachments = Some(attachments);
        m
    }

    fn source<'a>(item_id: &'a str, pending: bool, steer: bool) -> PromptSource<'a> {
        PromptSource {
            chat: "ahp-chat:/c1",
            client_id: "client-1",
            client_seq: None,
            item_id,
            pending,
            steer,
            sent_at: 7,
        }
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn message(text: &str, model_text: Option<&str>) -> Message {
        let mut meta = serde_json::Map::new();
        if let Some(m) = model_text {
            meta.insert(MODEL_TEXT_META_KEY.into(), json!(m));
        }
        Message {
            text: text.into(),
            origin: MessageOrigin {
                kind: MessageKind::User,
            },
            attachments: None,
            model: None,
            agent: None,
            meta: Some(meta),
        }
    }

    #[test]
    fn strips_wrapper_and_keeps_attribution() {
        let text = "preamble <cross_session_message from_session_id=\"s-1\" from_title='Build &amp; Test' kind=\"ask\">\n  Please run the checks.\n</cross_session_message> trailing";
        let env = parse_peer_envelope(text).unwrap();
        assert_eq!(env.body, "Please run the checks.");
        assert_eq!(env.sender_session_id.as_deref(), Some("s-1"));
        assert_eq!(env.sender_title.as_deref(), Some("Build & Test"));
        assert_eq!(env.attributes["kind"], "ask");
    }

    #[test]
    fn clean_prompt_prefers_model_text_and_falls_back_to_visible_text() {
        let m = message(
            "visible",
            Some("<cross_session_message from=\"a\">hello</cross_session_message>"),
        );
        let clean = clean_prompt(&m);
        assert_eq!(clean.text, "hello");
        assert_eq!(clean.peer.unwrap().sender_session_id.as_deref(), Some("a"));

        let plain = clean_prompt(&message("visible", Some("no wrapper here")));
        assert_eq!(plain.text, "visible");
        assert!(plain.peer.is_none());
        assert_eq!(clean_prompt(&message("v", None)).text, "v");
    }

    #[test]
    fn malformed_envelopes_are_not_parsed() {
        for bad in [
            "<cross_session_message from=\"a\">never closed",
            "<cross_session_messages>x</cross_session_message>",
            "<cross_session_message from=a>x</cross_session_message>",
            "<cross_session_message from=\"a>x</cross_session_message>",
            "<cross_session_message =\"a\">x</cross_session_message>",
            "",
        ] {
            assert!(parse_peer_envelope(bad).is_none(), "{bad}");
        }
        assert!(
            parse_peer_envelope("<cross_session_message>bare</cross_session_message>").is_some()
        );
    }

    #[test]
    fn inbound_is_keyed_and_carries_only_evidence() {
        let m = message(
            "visible",
            Some(
                "<cross_session_message session_id=\"peer-9\" title=\"Peer\">body</cross_session_message>",
            ),
        );
        let p = inbound_for(
            &PromptSource {
                chat: "ahp-chat:/c1",
                client_id: "client-1",
                client_seq: Some(4),
                item_id: "t1",
                pending: false,
                steer: false,
                sent_at: 7,
            },
            &m,
            &Attachments::default(),
        );
        assert_eq!(p.idempotency_key, "ahp:ahp-chat:/c1:t1");
        assert_eq!(p.transport, "ahp");
        assert_eq!(p.conversation_id, "ahp-chat:/c1");
        assert_eq!(p.sender_external_id, "client-1");
        assert_eq!(
            p.content_blocks,
            vec![ContentBlock::Text {
                text: "body".into()
            }]
        );
        assert_eq!(
            p.transport_meta["ahp"]["peer"]["sender_session_id"],
            "peer-9"
        );
        assert_eq!(p.transport_meta["ahp"]["peer"]["sender_title"], "Peer");
        assert_eq!(p.transport_meta["ahp"]["client_seq"], 4);
        assert_eq!(
            p.transport_meta["mode"], QUEUE_MODE,
            "a prompt is not steering"
        );
        assert_eq!(QUEUE_MODE, "queue");
        assert!(p.attachments.is_empty());

        let pending = inbound_for(
            &source("q1", true, false),
            &message("later", None),
            &Attachments::default(),
        );
        assert_eq!(pending.idempotency_key, "ahp:ahp-chat:/c1:pending:q1");
        assert!(pending.transport_meta["ahp"].get("peer").is_none());
        assert_eq!(pending.transport_meta["mode"], QUEUE_MODE);
    }

    #[test]
    fn a_steering_message_asks_the_host_to_steer_the_running_turn() {
        let p = inbound_for(
            &source("s1", true, true),
            &message("only compare prices", None),
            &Attachments::default(),
        );
        // The host reads the mode at the top level of transport_meta, beside the AHP evidence.
        assert_eq!(p.transport_meta["mode"], STEER_MODE);
        assert_eq!(STEER_MODE, "steer");
        assert_eq!(p.transport_meta["ahp"]["item_id"], "s1");
        assert_eq!(p.idempotency_key, "ahp:ahp-chat:/c1:pending:s1");
        assert_eq!(
            p.content_blocks,
            vec![ContentBlock::Text {
                text: "only compare prices".into()
            }]
        );
        assert!(p.attachments.is_empty());
    }

    #[test]
    fn an_inline_png_is_staged_by_content_hash_and_travels_without_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("state").join("senses").join("ahp-staging");
        let stager = Stager::new(Some(staging.clone()));
        let m = with_attachments("", vec![embedded("Screen Shot 1.png", "image/png", PNG)]);

        let staged = stager.stage(&m);
        assert!(staged.skipped.is_empty(), "{:?}", staged.skipped);
        let [r] = staged.refs.as_slice() else {
            panic!("one ref: {:?}", staged.refs)
        };
        let hash: String = Sha256::digest(PNG)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(r.handle, format!("attachment:ahp:{hash}"));
        assert_eq!(r.mime, "image/png");
        assert_eq!(r.bytes, PNG.len() as u64);
        assert_eq!(r.name.as_deref(), Some("Screen Shot 1.png"));
        let path = PathBuf::from(r.path.as_deref().unwrap());
        assert!(path.is_absolute());
        assert_eq!(path.parent().unwrap(), staging.canonicalize().unwrap());
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            format!("{hash}-ScreenShot1.png")
        );
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&staging), 0o700);
        }

        // The same picture again is the same file; no temporary file is left behind.
        assert_eq!(stager.stage(&m).refs, staged.refs);
        assert_eq!(files_in(&staging), vec![format!("{hash}-ScreenShot1.png")]);

        // An image-only prompt is the attachment alone: no blank words.
        let p = inbound_for(&source("t1", false, false), &m, &staged);
        assert!(p.content_blocks.is_empty());
        assert_eq!(p.attachments, staged.refs);
        let summary = &p.transport_meta["ahp"]["attachments"][0];
        assert_eq!(summary["type"], "embeddedResource");
        assert_eq!(summary["label"], "Screen Shot 1.png");
        assert_eq!(summary["contentType"], "image/png");
        assert_eq!(summary["handle"], r.handle.as_str());
        assert!(
            summary.get("data").is_none(),
            "the bytes travel by file only"
        );
        assert!(p.transport_meta.get("attachment_errors").is_none());
    }

    #[test]
    fn the_type_comes_from_the_bytes_then_the_declared_type_then_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let stager = Stager::new(Some(dir.path().to_path_buf()));
        let mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2";
        let heic = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic";
        let cases: Vec<(MessageAttachment, Result<&str, &str>)> = vec![
            (embedded("a.jpg", "image/jpeg", PNG), Ok("image/png")),
            (
                embedded("b", "IMAGE/JPG; q=1", b"\xFF\xD8\xFF\xE0jfif"),
                Ok("image/jpeg"),
            ),
            (embedded("notes.txt", "", b"plain words"), Ok("text/plain")),
            (
                embedded("notes", "text/plain; charset=utf-8", b"hi"),
                Ok("text/plain"),
            ),
            (embedded("clip", "video/mp4", mp4), Ok("video/mp4")),
            (embedded("photo", "", heic), Ok("image/heic")),
            (
                embedded("doc", "application/octet-stream", b"%PDF-1.7"),
                Ok("application/pdf"),
            ),
            (
                embedded("fake.png", "image/png", b"not a picture"),
                Err("its content is not the image/png it claims to be"),
            ),
            (
                embedded("fake.png", "", b"not a picture"),
                Err("its content is not the image/png it claims to be"),
            ),
            (
                embedded("clip.heic", "image/heic", mp4),
                Err("its content is not the image/heic it claims to be"),
            ),
            (
                embedded("a.zip", "application/zip", b"PK\x03\x04"),
                Err("its type application/zip is not supported"),
            ),
            (
                embedded("blob", "", b"\x01\x02"),
                Err("its type application/octet-stream is not supported"),
            ),
        ];
        for (att, want) in cases {
            let label = summarize(&att)["label"].clone();
            let staged = stager.stage(&with_attachments("see", vec![att]));
            match want {
                Ok(mime) => {
                    assert_eq!(staged.refs.len(), 1, "{label}: {:?}", staged.skipped);
                    assert_eq!(staged.refs[0].mime, mime, "{label}");
                }
                Err(reason) => {
                    assert!(staged.refs.is_empty(), "{label}");
                    assert_eq!(staged.skipped[0].reason, reason, "{label}");
                }
            }
        }
    }

    #[test]
    fn what_cannot_be_staged_is_noted_for_the_model_and_refused_when_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut stager = Stager::new(Some(dir.path().join("staging")));
        stager.max_bytes = 64;
        stager.max_count = 4;
        let mut bad_base64 = embedded("bad", "image/png", PNG);
        if let MessageAttachment::EmbeddedResource(e) = &mut bad_base64 {
            e.data = "not base64!".into();
        }
        let link: MessageAttachment = serde_json::from_value(json!({
            "type": "resource", "label": "main.rs", "uri": "file:///w/main.rs",
            "contentType": "text/x-rust"}))
        .unwrap();
        let simple: MessageAttachment = serde_json::from_value(json!({
            "type": "simple", "label": "selection", "modelRepresentation": "fn main() {}"}))
        .unwrap();
        let m = with_attachments(
            "",
            vec![
                bad_base64,
                embedded("empty.png", "image/png", b""),
                link,
                simple,
                embedded("late.png", "image/png", PNG),
            ],
        );
        let staged = stager.stage(&m);
        assert!(staged.refs.is_empty());
        let reasons: Vec<(&str, &str, &str)> = staged
            .skipped
            .iter()
            .map(|s| (s.label.as_str(), s.kind.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            reasons,
            vec![
                ("bad", "embeddedResource", "its data is not valid base64"),
                ("empty.png", "embeddedResource", "it is empty"),
                (
                    "main.rs",
                    "resource",
                    "attachments sent as links are not fetched"
                ),
                (
                    "selection",
                    "simple",
                    "this kind of attachment is not forwarded"
                ),
                (
                    "late.png",
                    "embeddedResource",
                    "only the first 4 attachments of a message are forwarded"
                ),
            ]
        );
        assert_eq!(
            staged.refusal(),
            "the prompt has no text and none of its attachments can be used: \"bad\" its data \
             is not valid base64; \"empty.png\" it is empty; \"main.rs\" attachments sent as \
             links are not fetched; \"selection\" this kind of attachment is not forwarded; \
             \"late.png\" only the first 4 attachments of a message are forwarded"
        );
        assert_eq!(Attachments::default().refusal(), "the prompt is empty");

        // Too large is refused before any of it is decoded or written.
        let big = vec![0x89; 200];
        let staged = stager.stage(&with_attachments("", vec![embedded("big", "", &big)]));
        assert_eq!(
            staged.skipped[0].reason,
            "it is larger than the 64-byte limit"
        );
        assert!(!dir.path().join("staging").exists());

        // With words, the prompt goes ahead and the model is told what it cannot see.
        let m = with_attachments("what is in these?", vec![embedded("big", "", &big)]);
        let staged = stager.stage(&m);
        let p = inbound_for(&source("t2", false, false), &m, &staged);
        assert_eq!(
            p.content_blocks,
            vec![
                ContentBlock::Text {
                    text: "what is in these?".into()
                },
                ContentBlock::Text {
                    text: "[attachment \"big\" not forwarded: it is larger than the 64-byte limit]"
                        .into()
                },
            ]
        );
        assert_eq!(
            p.transport_meta["attachment_errors"],
            json!([{"name": "big", "type": "embeddedResource",
                    "reason": "it is larger than the 64-byte limit"}])
        );
        assert!(
            p.transport_meta["ahp"]["attachments"][0]
                .get("handle")
                .is_none()
        );

        // Without a staging folder nothing is written and the model hears why.
        let none = Stager::new(None).stage(&with_attachments("", vec![embedded("p.png", "", PNG)]));
        assert_eq!(
            none.skipped[0].reason,
            "this sense has no staging folder (start it with --staging-dir)"
        );
    }

    #[test]
    fn staged_file_names_and_labels_are_safe() {
        let hash = "0123456789abcdef";
        assert_eq!(
            file_name(hash, "../../etc/passwd", "text/plain"),
            format!("{hash}-etcpasswd.txt")
        );
        assert_eq!(file_name(hash, "..", "image/png"), format!("{hash}.png"));
        assert_eq!(
            file_name(hash, "日本.png", "image/png"),
            format!("{hash}-png.png")
        );
        assert_eq!(
            file_name(hash, "photo.JPG", "image/jpeg"),
            format!("{hash}-photo.JPG")
        );
        assert_eq!(
            file_name(hash, "photo.jpg", "image/png"),
            format!("{hash}-photo.jpg.png")
        );
        let long = "a".repeat(100);
        assert_eq!(
            file_name(hash, &long, "image/png"),
            format!("{hash}-{}.png", "a".repeat(64))
        );
        assert_eq!(
            display_name("  two\nlines \"quoted\"\t").as_deref(),
            Some("two lines quoted")
        );
        assert_eq!(display_name(" \n "), None);
        assert_eq!(display_name(&"b".repeat(300)).unwrap().len(), 120);
        // A label with nothing printable falls back to the attachment's type.
        let dir = tempfile::tempdir().unwrap();
        let staged = Stager::new(Some(dir.path().to_path_buf())).stage(&with_attachments(
            "x",
            vec![embedded("\n", "application/zip", b"PK")],
        ));
        assert_eq!(staged.skipped[0].label, "embeddedResource");
    }
}
