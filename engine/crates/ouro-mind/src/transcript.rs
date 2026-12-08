//! Raw transcript persistence. A span is written here BEFORE it leaves active context.

use ouro_core::Message;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum TranscriptError {
    #[error("cannot persist transcript at `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot serialize transcript: {0}")]
    Serialize(String),
}

pub trait TranscriptSink: Send + Sync {
    /// Durably stores `messages` and returns a bundle-relative pointer the model can read.
    fn persist(
        &self,
        session_id: &str,
        label: &str,
        messages: &[Message],
    ) -> Result<String, TranscriptError>;
}

/// Writes JSONL under `<bundle>/state/sessions/`. File names are content-addressed, so
/// persisting the same span twice is idempotent.
#[derive(Debug, Clone)]
pub struct FileTranscriptSink {
    dir: PathBuf,
}

fn safe_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "session".into()
    } else {
        cleaned
    }
}

impl FileTranscriptSink {
    pub fn for_bundle(bundle_root: &Path) -> Self {
        Self {
            dir: bundle_root.join("state").join("sessions"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

pub(crate) fn to_jsonl(messages: &[Message]) -> Result<String, TranscriptError> {
    let mut out = String::new();
    for m in messages {
        out.push_str(
            &serde_json::to_string(m).map_err(|e| TranscriptError::Serialize(e.to_string()))?,
        );
        out.push('\n');
    }
    Ok(out)
}

impl TranscriptSink for FileTranscriptSink {
    fn persist(
        &self,
        session_id: &str,
        label: &str,
        messages: &[Message],
    ) -> Result<String, TranscriptError> {
        let body = to_jsonl(messages)?;
        let hash: String = Sha256::digest(body.as_bytes())
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect();
        let file = format!(
            "{}-{}-{hash}.jsonl",
            safe_component(session_id),
            safe_component(label)
        );
        let path = self.dir.join(&file);
        let io_err = |source| TranscriptError::Io {
            path: path.clone(),
            source,
        };
        if !path.is_file() {
            fs::create_dir_all(&self.dir).map_err(io_err)?;
            let tmp = self.dir.join(format!("{file}.tmp"));
            let mut f = File::create(&tmp).map_err(io_err)?;
            f.write_all(body.as_bytes()).map_err(io_err)?;
            f.sync_all().map_err(io_err)?;
            drop(f);
            fs::rename(&tmp, &path).map_err(io_err)?;
        }
        Ok(format!("state/sessions/{file}"))
    }
}

/// In-memory sink for tests and simulation.
#[derive(Debug, Default)]
pub struct MemoryTranscriptSink {
    stored: Mutex<Vec<(String, Vec<Message>)>>,
}

impl MemoryTranscriptSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// `(pointer, messages)` in persist order.
    pub fn stored(&self) -> Vec<(String, Vec<Message>)> {
        self.stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl TranscriptSink for MemoryTranscriptSink {
    fn persist(
        &self,
        session_id: &str,
        label: &str,
        messages: &[Message],
    ) -> Result<String, TranscriptError> {
        let mut stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
        let pointer = format!(
            "state/sessions/{}-{}-{:04}.jsonl",
            safe_component(session_id),
            safe_component(label),
            stored.len()
        );
        stored.push((pointer.clone(), messages.to_vec()));
        Ok(pointer)
    }
}
