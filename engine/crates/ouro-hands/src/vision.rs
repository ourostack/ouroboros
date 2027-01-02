//! Read-only vision tool (`view_image`) that loads local PNG, JPEG, GIF, or
//! WebP files (up to 5 MiB) directly into the conversation as `ContentBlock::Media` pixels.

use crate::fs::{Access, Place, reach};
use crate::plain::{self, How};
use ouro_core::{
    ContentBlock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use serde_json::{Value, json};
use std::io::{Cursor, Read};
use std::path::Path;

/// Maximum local image size accepted by `view_image` (5 MiB).
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

pub struct VisionTools {
    place: Place,
}

impl VisionTools {
    pub fn new(place: impl Into<Place>) -> Self {
        Self {
            place: place.into(),
        }
    }

    fn view_image(
        &self,
        input: &Value,
        ctx: &ToolContext,
    ) -> Result<(String, ContentBlock), String> {
        let requested = input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`path` (non-empty string) is required".to_string())?;

        let claimed_mime = match input.get("mime_type") {
            None | Some(Value::Null) => None,
            // Some models fill every field, so a blank one says nothing about the image.
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .ok_or_else(|| "`mime_type` must be a string".to_string())?
                    .trim()
                    .to_ascii_lowercase();
                if !is_supported_mime(&raw) {
                    return Err(format!(
                        "unsupported `mime_type` `{raw}`; expected image/png, image/jpeg, image/gif, or image/webp"
                    ));
                }
                Some(raw)
            }
        };

        let root = self.place.root(ctx.trust)?;
        let path = reach(&self.place, requested, ctx, Access::Read)?;

        let meta =
            std::fs::metadata(&path).map_err(|e| format!("cannot read `{requested}`: {e}"))?;
        if !meta.is_file() {
            return Err(format!("`{requested}` is not a regular file"));
        }
        if meta.len() == 0 {
            return Err(format!("`{requested}` is empty"));
        }
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "`{requested}` is {} bytes; the limit is {MAX_IMAGE_BYTES} bytes (5 MiB)",
                meta.len()
            ));
        }

        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        let file = plain::open(&path, ctx.trust, How::Read)
            .map_err(|e| format!("cannot open `{requested}`: {e}"))?;
        file.take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("cannot read `{requested}`: {e}"))?;
        if bytes.is_empty() {
            return Err(format!("`{requested}` is empty"));
        }
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!(
                "`{requested}` exceeds the {MAX_IMAGE_BYTES}-byte (5 MiB) image limit"
            ));
        }

        let detected = detect_image_mime(&bytes).ok_or_else(|| {
            format!(
                "`{requested}` is not a supported image (magic bytes must be PNG, JPEG, GIF, or WebP)"
            )
        })?;

        if let Some(ext_mime) = extension_image_mime(&path)
            && ext_mime != detected
        {
            return Err(format!(
                "`{requested}` extension claims `{ext_mime}`, but magic bytes are `{detected}`"
            ));
        }
        if let Some(claimed) = claimed_mime
            && claimed != detected
        {
            return Err(format!(
                "`{requested}` claimed `{claimed}`, but magic bytes are `{detected}`"
            ));
        }

        // A file can have the right signature but no readable pixels. Bound the decode
        // by the same dimensions a provider will accept, even for a tiny compressed file.
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(ouro_core::MAX_IMAGE_PX);
        limits.max_image_height = Some(ouro_core::MAX_IMAGE_PX);
        let mut reader = image::ImageReader::new(Cursor::new(&bytes));
        reader.set_format(
            image::ImageFormat::from_mime_type(detected)
                .ok_or_else(|| format!("cannot decode `{requested}` as {detected}"))?,
        );
        reader.limits(limits);
        reader.decode().map_err(|e| {
            format!(
                "cannot decode `{requested}` as {detected}: {e}. Try another copy with view_image."
            )
        })?;

        let rel_path = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let b64 = encode_base64(&bytes);
        let media = ContentBlock::media(
            format!("data:{detected};base64,{b64}"),
            detected,
            Some(rel_path.clone()),
        );
        let summary = format!(
            "Loaded image `{rel_path}` ({detected}, {} bytes).",
            bytes.len()
        );
        Ok((summary, media))
    }
}

fn is_supported_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// Sniffs magic bytes for the four vision-safe image formats.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn extension_image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Standard RFC 4648 Base64 encoder (with `=` padding).
pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

impl ToolExecutor for VisionTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "view_image",
                "Load a PNG, JPEG, GIF or WebP file, up to 5 MiB, into the conversation so you can see it.",
                json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path of a PNG, JPEG, GIF or WebP image: workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."
                        },
                        "mime_type": {
                            "type": "string",
                            "enum": ["image/png", "image/jpeg", "image/gif", "image/webp"],
                            "description": "Optional expected MIME type to validate against the file's magic bytes."
                        }
                    }
                }),
            )
            .for_nothing()
            .with_effect(Effect::Read, false)
            .with_outside("a picture file"),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "view_image" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        match self.view_image(&call.input, ctx) {
            Ok((summary, media)) => ToolOutcome::ok_with_media(summary, vec![media]),
            Err(e) => ToolOutcome::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
                "iVBORw0KGgo=",
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(encode_base64(raw), *expected);
        }
    }

    #[test]
    fn detects_png_jpeg_gif_webp_and_rejects_others() {
        assert_eq!(
            detect_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]),
            Some("image/png")
        );
        assert_eq!(
            detect_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(detect_image_mime(b"GIF89a\x01\x00"), Some("image/gif"));
        assert_eq!(detect_image_mime(b"GIF87a\x01\x00"), Some("image/gif"));
        assert_eq!(
            detect_image_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(detect_image_mime(b"<svg></svg>"), None);
        assert_eq!(detect_image_mime(b"%PDF-1.7"), None);
        assert_eq!(detect_image_mime(b"RIFF\x24\x00\x00\x00WAVEfmt "), None);
    }
}
