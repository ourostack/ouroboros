#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_sense_sdk::media::{extension_for_mime, mime_for_extension, name_for_type, sniff_mime};

fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
    let mut b = vec![0, 0, 0, 0x1c];
    b.extend_from_slice(b"ftyp");
    b.extend_from_slice(brand);
    b.extend_from_slice(&[0, 0, 0, 0]);
    b
}

#[test]
fn bytes_tell_audio_from_images() {
    let cases: Vec<(Vec<u8>, Option<&str>)> = vec![
        // The head of the iPhone voice note that arrived labelled image/heic.
        (
            b"\x00\x00\x00\x1cftypM4A \x00\x00\x00\x00".to_vec(),
            Some("audio/mp4"),
        ),
        (ftyp(b"M4B "), Some("audio/mp4")),
        (ftyp(b"heic"), Some("image/heic")),
        (ftyp(b"mif1"), Some("image/heic")),
        (ftyp(b"mp42"), Some("video/mp4")),
        (ftyp(b"qt  "), Some("video/quicktime")),
        (b"\x00\x00\x00\x1cftypM4".to_vec(), None),
        (b"caff\x00\x01\x00\x00".to_vec(), Some("audio/x-caf")),
        (b"OggS\x00\x02".to_vec(), Some("audio/ogg")),
        (b"#!AMR\n".to_vec(), Some("audio/amr")),
        (b"ID3\x04\x00\x00".to_vec(), Some("audio/mpeg")),
        (vec![0xFF, 0xFB, 0x90, 0x64], Some("audio/mpeg")),
        (vec![0xFF, 0xF1, 0x50, 0x80], Some("audio/aac")),
        (vec![0xFF, 0xF9, 0x50, 0x80], Some("audio/aac")),
        (b"RIFF\0\0\0\0WAVEfmt ".to_vec(), Some("audio/wav")),
        (vec![0xFF, 0xD8, 0xFF, 0xE0], Some("image/jpeg")),
        (b"\x89PNG\r\n\x1a\n".to_vec(), Some("image/png")),
        (vec![0xFF], None),
        // Stray bytes that only look like a frame: a reserved version, bitrate or sample rate.
        (vec![0xFF, 0xEB, 0x90, 0x64], None),
        (vec![0xFF, 0xFB, 0xF0, 0x64], None),
        (vec![0xFF, 0xFB, 0x9C, 0x64], None),
        (vec![], None),
    ];
    for (bytes, want) in cases {
        assert_eq!(sniff_mime(&bytes), want, "{bytes:?}");
    }
}

#[test]
fn extensions_and_types_map_both_ways() {
    for (ext, mime) in [
        ("m4a", "audio/mp4"),
        (".MP3", "audio/mpeg"),
        ("caf", "audio/x-caf"),
        ("aac", "audio/aac"),
        ("opus", "audio/ogg"),
        ("amr", "audio/amr"),
        ("heif", "image/heic"),
        ("JPEG", "image/jpeg"),
        ("MOV", "video/quicktime"),
        ("webm", "video/webm"),
        ("3gp", "video/3gpp"),
        ("vcf", "text/vcard"),
    ] {
        assert_eq!(mime_for_extension(ext), Some(mime), "{ext}");
    }
    assert_eq!(mime_for_extension("docx"), None);
    for (mime, ext) in [
        ("audio/mp4", "m4a"),
        ("audio/x-caf", "caf"),
        ("audio/ogg", "ogg"),
        ("audio/amr", "amr"),
        ("audio/aac", "aac"),
        ("application/zip", "bin"),
    ] {
        assert_eq!(extension_for_mime(mime), ext, "{mime}");
    }
}

#[test]
fn names_carry_one_extension_true_to_the_type() {
    let cases = [
        ("Audio Message.mp3.mp3", "audio/mp4", "Audio Message.m4a"),
        ("Audio Message.caf", "audio/x-caf", "Audio Message.caf"),
        ("IMG_0001.HEIC", "image/jpeg", "IMG_0001.jpg"),
        ("song.mp3", "audio/mpeg", "song.mp3"),
        ("notes", "text/plain", "notes.txt"),
        ("notes.md", "text/plain", "notes.md"),
        ("a.jpeg", "image/jpeg", "a.jpeg"),
        ("x.mp3.mp3", "audio/mpeg", "x.mp3"),
        ("report.final.pdf", "application/pdf", "report.final.pdf"),
        ("  .mp3.mp3 ", "audio/mp4", ".mp3.m4a"),
        ("", "audio/mp4", "attachment.m4a"),
        (".m4a", "audio/mp4", ".m4a.m4a"),
        ("archive.zip", "application/zip", "archive.zip"),
        ("", "application/zip", "attachment.bin"),
    ];
    for (name, mime, want) in cases {
        assert_eq!(name_for_type(name, mime), want, "{name:?} as {mime}");
    }
}
