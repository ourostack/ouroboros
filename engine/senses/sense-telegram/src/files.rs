//! Fetches the file a person sent and stages it for the host, which opens or transcribes it.

use crate::TRANSPORT;
use crate::api::TelegramApi;
use crate::outbound::lock;
use crate::update::IncomingFile;
use ouro_sense_sdk::media::{extension_for_mime, mime_for_extension, name_for_type, sniff_mime};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{AttachmentRef, InboundParams, RpcError, code, now_ms};
use serde_json::json;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A file as the agent gets it, or why it isn't there.
type Got = Result<AttachmentRef, String>;

pub struct Files {
    api: Arc<TelegramApi>,
    /// Under the host's `state/senses`, or it won't open what is staged here.
    dir: Option<PathBuf>,
    telemetry: Arc<dyn TelemetrySink>,
    stop: Arc<AtomicBool>,
    /// The newest one, so a message the host couldn't take yet isn't fetched again on each try.
    last: Mutex<Option<(String, Got)>>,
}

impl Files {
    pub fn new(
        api: Arc<TelegramApi>,
        dir: Option<PathBuf>,
        telemetry: Arc<dyn TelemetrySink>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            api,
            dir,
            telemetry,
            stop,
            last: Mutex::new(None),
        }
    }

    /// Puts `file` into the message it came with, or says there why it is missing. False when the
    /// sense is stopping: the message must stay with Telegram, which hands it over again.
    #[must_use]
    pub fn attach(&self, update_id: u64, file: &IncomingFile, params: &mut InboundParams) -> bool {
        let id = format!("{update_id}-{}", plain(&file.unique_id));
        let kept = (lock(&self.last).as_ref())
            .filter(|(of, _)| *of == id)
            .map(|(_, got)| got.clone());
        let Some(got) = kept.or_else(|| self.fetch(&id, file)) else {
            return false;
        };
        match &got {
            Ok(staged) => params.attachments.push(staged.clone()),
            Err(reason) => {
                let name = file.name.as_deref().unwrap_or(file.what);
                params.transport_meta["attachment_errors"] =
                    json!([{"name": name, "reason": reason}]);
            }
        }
        *lock(&self.last) = Some((id, got));
        true
    }

    fn fetch(&self, id: &str, file: &IncomingFile) -> Option<Got> {
        let mut got = self.stage(id, file);
        if got.as_ref().is_err_and(|e| e.code == code::RETRYABLE) && !self.stopping() {
            std::thread::sleep(Duration::from_secs(1));
            got = self.stage(id, file);
        }
        if got.is_err() && self.stopping() {
            return None;
        }
        if let (Err(_), Some(dir)) = (&got, &self.dir) {
            let _ = std::fs::remove_file(part(dir, id));
        }
        Some(got.map_err(|e| {
            let reason = why(file, &e);
            self.telemetry.emit(
                TelemetryEvent::new("sense_telegram", "file_not_fetched", Level::Warn, now_ms())
                    .attr("error", reason.clone()),
            );
            reason
        }))
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn stage(&self, id: &str, file: &IncomingFile) -> Result<AttachmentRef, RpcError> {
        let unsaved = |e: std::io::Error| {
            let why = format!("it couldn't be saved on this computer: {}", e.kind());
            RpcError::new(code::TERMINAL, why)
        };
        let dir = self.dir.as_ref().ok_or_else(|| {
            let why = "this sense has no folder to keep files in (start it with --staging-dir)";
            RpcError::new(code::TERMINAL, why)
        })?;
        let from = self.api.file_path(&file.id)?;
        let mut body = self.api.download(&from)?;
        std::fs::create_dir_all(dir).map_err(unsaved)?;
        // Renamed into place once whole: the host may be reading an earlier copy.
        let part = part(dir, id);
        let mut out = File::create(&part).map_err(unsaved)?;
        let (mut head, mut bytes, mut buf) = (Vec::new(), 0, vec![0; 64 * 1024]);
        loop {
            if self.stopping() {
                return Err(RpcError::new(code::RETRYABLE, "the sense is stopping"));
            }
            let n = body.read(&mut buf).map_err(|e| {
                let why = format!("the connection was lost partway: {}", e.kind());
                RpcError::new(code::RETRYABLE, why)
            })?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(unsaved)?;
            head.extend_from_slice(&buf[..n.min(16_usize.saturating_sub(head.len()))]);
            bytes += n as u64;
        }
        drop(out);
        let mime = type_of(&head, file, &from);
        let name = name_for_type(file.name.as_deref().unwrap_or(file.what), &mime);
        let path = dir.join(match extension(&name) {
            Some(ext) => format!("{id}.{}", plain(ext)),
            None => id.to_string(),
        });
        std::fs::rename(&part, &path).map_err(unsaved)?;
        Ok(AttachmentRef {
            handle: format!("attachment:{TRANSPORT}:{id}"),
            mime,
            bytes,
            name: Some(name),
            path: Some(path.to_string_lossy().into_owned()),
        })
    }
}

/// Where a file is until all of it is here.
fn part(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.part"))
}

/// Why the file isn't there, for the agent to act on.
fn why(file: &IncomingFile, e: &RpcError) -> String {
    if !e.message.contains("file is too big") {
        return e.message.clone();
    }
    let size = file.bytes.map_or_else(String::new, |bytes| {
        format!(" ({:.1} MB)", bytes as f64 / (1024.0 * 1024.0))
    });
    format!(
        "it is too big{size}: Telegram gives bots files of up to 20 MB, so ask for a smaller copy or a link to it"
    )
}

/// What the bytes show, else what Telegram said, else what the name says.
fn type_of(head: &[u8], file: &IncomingFile, from: &str) -> String {
    let said = file.mime.as_deref().unwrap_or_default();
    let said = said.split(';').next().unwrap_or_default().trim();
    let said = said.to_ascii_lowercase();
    if let Some(shown) = sniff_mime(head) {
        // Sound alone can sit in a video's container.
        let sound = shown.starts_with("video/") && said.starts_with("audio/");
        return if sound { said } else { shown.into() };
    }
    let named = || {
        let ext = file.name.as_deref().and_then(extension);
        mime_for_extension(ext.or_else(|| extension(from))?)
    };
    let claimed = Some(said).filter(|said| !said.is_empty());
    let claimed = claimed.or_else(|| named().map(str::to_string));
    // The bytes of these always show it, so this is something else; the host refuses a wrong claim.
    let disproved = |mime: &String| {
        ["png", "jpg", "gif", "webp", "heic", "pdf"].contains(&extension_for_mime(mime))
    };
    claimed
        .filter(|mime| !disproved(mime))
        .unwrap_or_else(|| "application/octet-stream".into())
}

fn extension(name: &str) -> Option<&str> {
    Path::new(name).extension().and_then(|ext| ext.to_str())
}

/// `raw` as part of a file's name, short enough for any disk.
fn plain(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect()
}

/// Where files go when the sense keeps its place in `offset_file`: beside it.
pub(crate) fn beside(offset_file: &Path) -> PathBuf {
    offset_file.with_file_name("staging")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(name: Option<&str>, mime: Option<&str>, head: &[u8], from: &str) -> String {
        let file = IncomingFile {
            name: name.map(str::to_string),
            mime: mime.map(str::to_string),
            ..IncomingFile::default()
        };
        type_of(head, &file, from)
    }

    #[test]
    fn a_type_is_what_the_bytes_show_then_what_telegram_said_then_the_name() {
        let mp4 = b"\0\0\0\x20ftypisom\0\0\0\0";
        assert_eq!(
            told(None, None, b"\xFF\xD8\xFF\xE0", "p/1.png"),
            "image/jpeg"
        );
        assert_eq!(told(None, None, mp4, "v/1.mp4"), "video/mp4");
        assert_eq!(told(None, Some("audio/mp4"), mp4, "m/1.m4a"), "audio/mp4");
        assert_eq!(
            told(None, Some("Text/CSV; charset=utf-8"), b"a,b", "d/1.csv"),
            "text/csv"
        );
        assert_eq!(told(Some("notes.txt"), None, b"hi", "d/1"), "text/plain");
        assert_eq!(told(None, None, b"hi", "d/1.txt"), "text/plain");
        for claim in ["image/png", "application/pdf"] {
            let shown = told(Some("a.png"), Some(claim), b"MZ", "d/1");
            assert_eq!(shown, "application/octet-stream");
        }
        assert_eq!(told(None, None, b"?", "d/1"), "application/octet-stream");
    }
}
