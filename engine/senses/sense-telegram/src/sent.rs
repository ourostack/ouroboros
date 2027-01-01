//! How far each message got, kept in a file so a restart doesn't send a part again.
//!
//! The host sends a message it holds no receipt for again under the same key. Telegram takes a
//! repeat as a new message, so only this record tells the two apart.

use crate::outbound::{BoundedMap, lock};
use ouro_sense_sdk::OffsetFile;
use ouro_sense_sdk::now_ms;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// 512 messages: #5533 2026-12-30, the number Teams keeps, a guess at far more than one agent
// sends while the host still resends; raise it if a repeat ever gets past
const REMEMBERED: usize = 512;

/// How far one message got.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Progress {
    /// The message id of each part of the text that arrived.
    pub words: Vec<String>,
    /// Which of those parts, counted from 0, still show only their first words.
    #[serde(default)]
    pub short: Vec<usize>,
    /// Each file done with: its message's id, or why it isn't there.
    pub files: Vec<Result<String, String>>,
    /// The next part is on its way.
    pub sending: bool,
    /// Why nobody knows whether the next part is there. Nothing is sent after it.
    pub unanswered: Option<String>,
}

pub(crate) struct Sent {
    messages: Mutex<BoundedMap<Progress>>,
    file: Option<OffsetFile<Vec<(String, Progress)>>>,
    telemetry: Arc<dyn TelemetrySink>,
}

impl Sent {
    /// In memory only without a `path`. A file that can't be read starts an empty record.
    pub fn open(path: Option<PathBuf>, telemetry: Arc<dyn TelemetrySink>) -> Self {
        let sent = Self {
            messages: Mutex::new(BoundedMap::new(REMEMBERED)),
            file: path.map(OffsetFile::new),
            telemetry,
        };
        match sent.file.as_ref().map(OffsetFile::load) {
            Some(Ok(Some(saved))) => {
                let mut messages = lock(&sent.messages);
                for (key, mut at) in saved {
                    if std::mem::take(&mut at.sending) {
                        at.unanswered =
                            Some("the Telegram sense stopped before the answer came".into());
                    }
                    messages.insert(&key, at);
                }
            }
            Some(Err(e)) => sent.report("sent_not_read", &e),
            Some(Ok(None)) | None => {}
        }
        sent
    }

    pub fn get(&self, key: &str) -> Progress {
        lock(&self.messages).get(key).cloned().unwrap_or_default()
    }

    pub fn save(&self, key: &str, at: &Progress) {
        let mut messages = lock(&self.messages);
        messages.insert(key, at.clone());
        let Some(file) = &self.file else { return };
        // The message still goes out: a restart that repeats it is better than silence.
        if let Err(e) = file.save(&messages.entries()) {
            self.report("sent_not_saved", &e);
        }
    }

    fn report(&self, name: &'static str, e: &std::io::Error) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_telegram", name, Level::Warn, now_ms())
                .attr("error", e.to_string()),
        );
    }
}

/// Where the record goes when the sense keeps its place in `offset_file`: beside it. The name
/// differs before its extension, because both are written through `<name>.tmp`.
pub(crate) fn beside(offset_file: &Path) -> PathBuf {
    let stem = offset_file.file_stem().unwrap_or_default();
    offset_file.with_file_name(format!("{}-sent.json", stem.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_never_shares_the_offset_files_temporary_name() {
        for name in ["offset", "offset.json"] {
            let offset = Path::new("telegram").join(name);
            let record = beside(&offset);
            assert_eq!(record, Path::new("telegram").join("offset-sent.json"));
            assert_ne!(record.with_extension("tmp"), offset.with_extension("tmp"));
        }
    }
}
