//! Pictures as Teams shows them. A bot's picture travels inside its message, needs no upload or
//! permission, and has limits that Teams doesn't enforce: it takes a bigger or stranger one and
//! then shows nothing. So every picture is made to fit here, before it is sent.
//! <https://learn.microsoft.com/microsoftteams/platform/bots/how-to/agents-inline-images>

use base64::Engine as _;
use ouro_sense_sdk::AttachmentRef;
use ouro_sense_sdk::media::{extension_for_mime, sniff_mime};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_SIDE: u32 = 1024;
const MAX_BYTES: usize = 1024 * 1024;
/// The host allows a file up to 25 MB; nothing bigger is read here.
const MAX_READ: u64 = 25 * 1024 * 1024;
/// Making a picture smaller takes about a second. Every Teams chat waits meanwhile, and the host
/// allows this much for each picture (`receipt_timeout`).
const PATIENCE: Duration = Duration::from_secs(12);

/// The message attachment showing `a`, or why Teams can't show it.
pub(crate) fn inline(a: &AttachmentRef) -> Result<Value, String> {
    let path = a.path.as_deref().ok_or("its file isn't here")?;
    let path = Path::new(path);
    let unread = |e: std::io::Error| format!("its file can't be read: {}", e.kind());
    if std::fs::metadata(path).map_err(unread)?.len() > MAX_READ {
        return Err("it is too big".into());
    }
    let bytes = std::fs::read(path).map_err(unread)?;
    let mime = sniff_mime(&bytes).unwrap_or_default();
    if !mime.starts_with("image/") {
        return Err("Teams takes only pictures from an agent".into());
    }
    let (mime, bytes) = if fits(mime, &bytes) {
        (mime, bytes)
    } else {
        // Lines and words stay sharp in a PNG, so a PNG only turns into a JPEG to get small enough.
        let until = Instant::now() + PATIENCE;
        let as_png = (mime == "image/png").then(|| smaller(path, "image/png", until));
        match as_png {
            Some(Ok(png)) if fits("image/png", &png) => ("image/png", png),
            _ => ("image/jpeg", smaller(path, "image/jpeg", until)?),
        }
    };
    if !fits(mime, &bytes) {
        return Err("it is still too big for Teams after making it smaller".into());
    }
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let stem = Path::new(a.name.as_deref().unwrap_or("picture")).file_stem();
    let stem = stem.map_or_else(|| "picture".into(), |s| s.to_string_lossy());
    Ok(json!({
        "contentType": mime,
        "contentUrl": format!("data:{mime};base64,{data}"),
        "name": format!("{stem}.{}", extension_for_mime(mime)),
    }))
}

fn fits(mime: &str, bytes: &[u8]) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/gif")
        && bytes.len() <= MAX_BYTES
        && size(bytes).is_some_and(|(w, h)| w.max(h) <= MAX_SIDE)
}

/// `(width, height)` of a PNG, GIF or JPEG, as its header has it.
fn size(b: &[u8]) -> Option<(u32, u32)> {
    let be = |i: usize| {
        Some(u32::from(u16::from_be_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let le = |i: usize| {
        Some(u32::from(u16::from_le_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    match sniff_mime(b)? {
        "image/png" => Some((be(16)? << 16 | be(18)?, be(20)? << 16 | be(22)?)),
        "image/gif" => Some((le(6)?, le(8)?)),
        "image/jpeg" => {
            let mut i = 2;
            loop {
                match (*b.get(i)?, *b.get(i + 1)?) {
                    (0xff, 0xff) => i += 1,
                    (0xff, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) => {
                        return Some((be(i + 7)?, be(i + 5)?));
                    }
                    (0xff, 0x01 | 0xd0..=0xd7) => i += 2,
                    (0xff, _) => i += 2 + be(i + 2)? as usize,
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

/// The picture at `path`, the right way up and at most [`MAX_SIDE`] pixels on a side, as `mime`.
fn smaller(path: &Path, mime: &str, until: Instant) -> Result<Vec<u8>, String> {
    let work = tempfile::tempdir().map_err(|e| format!("no scratch folder: {e}"))?;
    let out = work
        .path()
        .join("picture")
        .with_extension(extension_for_mime(mime));
    let mut cmd = if cfg!(target_os = "macos") {
        let mut cmd = Command::new("/usr/bin/osascript");
        let script = include_str!("../../../crates/ouro-sense-host/src/still.js");
        cmd.args(["-l", "JavaScript", "-e", script]);
        cmd.arg(path).arg(&out).arg(MAX_SIDE.to_string());
        cmd
    } else {
        let mut cmd = Command::new("ffmpeg");
        // A local picture and nothing it points to: see the host's own `preview`.
        cmd.args(["-nostdin", "-y", "-loglevel", "error"]);
        cmd.args(["-protocol_whitelist", "file", "-format_whitelist"]);
        cmd.arg("image2,png_pipe,jpeg_pipe,webp_pipe,gif,bmp_pipe,tiff_pipe,mov,heif");
        let scale = format!(
            "scale='min({MAX_SIDE},iw)':'min({MAX_SIDE},ih)':force_original_aspect_ratio=decrease"
        );
        cmd.arg("-i")
            .arg(path)
            .args(["-vf", &scale, "-frames:v", "1", "-q:v", "3"]);
        cmd.arg(&out);
        cmd
    };
    let failed = |why: String| format!("it couldn't be made small enough for Teams: {why}");
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed(format!("{}: {e}", cmd.get_program().to_string_lossy())))?;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed("it took too long".into()));
            }
        }
    }
    std::fs::read(&out).map_err(|_| failed("it can't be read as a picture".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_comes_from_the_header() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 1, 0, 2, 0, 0, 3, 4]);
        assert_eq!(size(&png), Some((65_538, 772)));
        assert_eq!(size(b"GIF89a\x02\x01\x04\x03"), Some((258, 772)));
        let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\xc2\0\x0b\x08\x01\x02\x03\x04";
        assert_eq!(size(jpeg), Some((772, 258)));
        for cut in [
            &jpeg[..12],
            b"\xff\xd8\xff",
            b"\xff\xd8\xff\xe0\0\x02xx",
            b"plain",
        ] {
            assert_eq!(size(cut), None);
        }
    }

    #[test]
    fn what_teams_would_show_as_nothing_does_not_fit() {
        let png = |w: u16, len: usize| {
            let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0".to_vec();
            b.extend(w.to_be_bytes());
            b.extend([0, 0, 4, 0]);
            b.resize(len, 0);
            b
        };
        assert!(fits("image/png", &png(1024, MAX_BYTES)));
        assert!(!fits("image/png", &png(1025, 100)));
        assert!(!fits("image/png", &png(1024, MAX_BYTES + 1)));
        assert!(!fits("image/webp", b"RIFF\0\0\0\0WEBPVP8 "));
    }
}
