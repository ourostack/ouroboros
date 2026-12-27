//! Only bytes and display metadata cross the wire, inside the signed and sealed message.
//! A path is always local: the host's checked copy going out, our own private copy coming in.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::media::{extension_for_mime, name_for_type, sniff_mime};
use ouro_sense_sdk::{AttachmentRef, RpcError, code};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

// #4015, 2026-12-27: base64 twice takes 16/9 of the original size. 512 KiB leaves
// over 110 KiB of the relay's 1 MiB for text, signatures and other fields. Check the
// final body too. Use AHP's ten-file bound to limit disk writes from one small request.
pub(crate) const MAX_BYTES: u64 = 512 * 1024;
const MAX_FILES: usize = 10;
const LIMIT: &str =
    "A2A takes up to 10 files and 512 KiB total. Send smaller files or split the message.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePart {
    name: Option<String>,
    mime: String,
    data: String,
}

pub(crate) fn encode(files: &[AttachmentRef]) -> Result<Value, RpcError> {
    let fail = |why| RpcError::new(code::TERMINAL, why);
    let mut left = MAX_BYTES;
    if files.len() > MAX_FILES {
        return Err(fail(LIMIT));
    }
    let mut parts = Vec::new();
    for file in files {
        left = left.checked_sub(file.bytes).ok_or_else(|| fail(LIMIT))?;
        let path = file
            .path
            .as_deref()
            .ok_or_else(|| fail("missing staged A2A file"))?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(file.bytes + 1).read_to_end(&mut bytes))
            .map_err(|e| {
                RpcError::new(code::TERMINAL, format!("cannot read staged A2A file: {e}"))
            })?;
        let hash = format!("{:x}", Sha256::digest(&bytes));
        if bytes.is_empty()
            || bytes.len() as u64 != file.bytes
            || file.handle != format!("attachment:outbound:{}", &hash[..16])
        {
            return Err(fail("The staged A2A file changed. Attach it again."));
        }
        parts.push(FilePart {
            name: file.name.clone(),
            mime: file.mime.clone(),
            data: STANDARD.encode(bytes),
        });
    }
    serde_json::to_value(parts).map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
}

const INVALID: (u16, &str) = (400, "invalid_attachments");
pub(crate) const STAGING_FAILED: &str = "attachment_staging_failed";

pub(crate) fn receive(dir: &Path, parts: Value) -> Result<Vec<AttachmentRef>, (u16, &'static str)> {
    if !parts
        .as_array()
        .is_some_and(|p| (1..=MAX_FILES).contains(&p.len()))
    {
        return Err(INVALID);
    }
    let parts: Vec<FilePart> = serde_json::from_value(parts).map_err(|_| INVALID)?;
    let mut left = MAX_BYTES;
    let mut decoded = Vec::new();
    for part in parts {
        let bytes = STANDARD.decode(part.data).map_err(|_| INVALID)?;
        left = left.checked_sub(bytes.len() as u64).ok_or((413, LIMIT))?;
        if bytes.is_empty() || part.mime.is_empty() || part.mime.contains(char::is_control) {
            return Err(INVALID);
        }
        let mime = match sniff_mime(&bytes) {
            Some(mime) => mime.to_owned(),
            None => {
                let mime = part.mime.to_ascii_lowercase();
                if matches!(
                    mime.as_str(),
                    "image/png"
                        | "image/jpeg"
                        | "image/gif"
                        | "image/webp"
                        | "image/heic"
                        | "application/pdf"
                ) {
                    return Err(INVALID);
                }
                mime
            }
        };
        let name = part.name.map(|name| {
            let leaf = name.rsplit(['/', '\\']).next().unwrap_or_default();
            let label = leaf
                .replace(['"', '[', ']'], " ")
                .replace(char::is_control, " ");
            // #4015, 2026-12-27: match the host's MAX_NAME_CHARS for peer labels.
            name_for_type(&label.chars().take(120).collect::<String>(), &mime)
        });
        decoded.push((bytes, mime, name));
    }
    decoded
        .into_iter()
        .map(|(bytes, mime, name)| {
            let hash = format!("{:x}", Sha256::digest(&bytes));
            let path = stage(dir, &hash, &mime, &bytes).map_err(|_| (503, STAGING_FAILED))?;
            Ok(AttachmentRef {
                handle: format!("attachment:a2a:{hash}"),
                path: Some(path.to_string_lossy().into_owned()),
                name,
                mime,
                bytes: bytes.len() as u64,
            })
        })
        .collect()
}

fn stage(dir: &Path, hash: &str, mime: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let mut folder = std::fs::DirBuilder::new();
    let mut file = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        folder.mode(0o700);
        file.mode(0o600);
    }
    folder.recursive(true).create(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(std::io::Error::other("the staging folder is a link"));
    }
    let dir = dir.canonicalize()?;
    let path = dir.join(format!("{hash}.{}", extension_for_mime(mime)));
    let tmp = dir.join(crate::crypto::random_id().map_err(std::io::Error::other)?);
    let mut out = file.create_new(true).write(true).open(&tmp)?;
    let written = out.write_all(bytes);
    drop(out);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}
