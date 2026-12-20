//! What a received or sent file is, told the same way by the host and every sense: the type
//! its bytes show, the type an extension names, and the name a person sees for it.

use std::path::Path;

/// The type a file's first bytes show, for the formats senses carry. Sixteen bytes are enough.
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
        // An ISO media file says what it holds by its brand: an iPhone voice note is `M4A `.
        return match &head[8..12] {
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs"
            | b"mif1" | b"msf1" => Some("image/heic"),
            b"M4A " | b"M4B " | b"M4P " => Some("audio/mp4"),
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"M4V " => Some("video/mp4"),
            // An iPhone video is QuickTime.
            b"qt  " => Some("video/quicktime"),
            b"3gp4" | b"3gp5" | b"3gp6" | b"3g2a" => Some("video/3gpp"),
            _ => None,
        };
    }
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("video/webm");
    }
    if head.starts_with(b"caff") {
        return Some("audio/x-caf");
    }
    if head.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if head.starts_with(b"#!AMR") {
        return Some("audio/amr");
    }
    if head.starts_with(b"ID3") || mpeg_layer3_frame(head) {
        return Some("audio/mpeg");
    }
    if head.len() >= 2 && head[0] == 0xFF && head[1] & 0xF6 == 0xF0 {
        return Some("audio/aac");
    }
    None
}

/// An MPEG audio frame header: sync, a real version, layer III, and a bitrate and sample rate
/// that aren't the reserved values, so a stray `0xFF` byte isn't taken for music.
fn mpeg_layer3_frame(head: &[u8]) -> bool {
    head.len() >= 3
        && head[0] == 0xFF
        && head[1] & 0xE6 == 0xE2
        && head[1] & 0x18 != 0x08
        && head[2] & 0xF0 != 0xF0
        && head[2] & 0x0C != 0x0C
}

/// The type a file extension (with or without its dot) names, when it is one senses carry.
pub fn mime_for_extension(ext: &str) -> Option<&'static str> {
    Some(
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "heic" | "heif" => "image/heic",
            "pdf" => "application/pdf",
            "txt" | "md" => "text/plain",
            "mp3" => "audio/mpeg",
            "m4a" => "audio/mp4",
            "aac" => "audio/aac",
            "caf" => "audio/x-caf",
            "ogg" | "oga" | "opus" => "audio/ogg",
            "amr" => "audio/amr",
            "wav" => "audio/wav",
            "mp4" | "m4v" => "video/mp4",
            "mov" => "video/quicktime",
            "webm" => "video/webm",
            "3gp" | "3g2" => "video/3gpp",
            "vcf" => "text/vcard",
            _ => return None,
        },
    )
}

/// The usual extension for a type, `bin` for one senses don't name.
pub fn extension_for_mime(mime: &str) -> &'static str {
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
        "audio/aac" => "aac",
        "audio/x-caf" => "caf",
        "audio/ogg" => "ogg",
        "audio/amr" => "amr",
        "audio/wav" => "wav",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "video/3gpp" => "3gp",
        "text/vcard" => "vcf",
        _ => "bin",
    }
}

/// A received file's name made true to its type: trailing extensions that name a known type
/// (`Audio Message.mp3.mp3`) give way to the one its type has (`Audio Message.m4a`). A name
/// whose extension is unknown, or a type with no extension of its own, is left as it is.
pub fn name_for_type(name: &str, mime: &str) -> String {
    let name = name.trim();
    let ext = extension_for_mime(mime);
    if ext == "bin" {
        return if name.is_empty() {
            "attachment.bin".into()
        } else {
            name.into()
        };
    }
    let mut stem = name;
    let mut kept = None;
    while let Some(e) = Path::new(stem).extension().and_then(|e| e.to_str()) {
        let Some(named) = mime_for_extension(e) else {
            break;
        };
        // The last extension stays when it already names the type (`notes.md`, `a.jpeg`).
        if kept.is_none() && named == mime {
            kept = Some(e);
        }
        stem = &stem[..stem.len() - e.len() - 1];
    }
    let ext = kept.unwrap_or(ext);
    if stem.is_empty() {
        format!("attachment.{ext}")
    } else {
        format!("{stem}.{ext}")
    }
}
