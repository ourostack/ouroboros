//! Files BlueBubbles didn't have yet when their message came.
//!
//! BlueBubbles posts a message as soon as Messages writes it, often before Messages has its photo,
//! and answers HTTP 500 for a file that isn't on disk. The message goes ahead without the file, and
//! the file is asked for again until it comes ([`crate::Webhook::fetch_late`]). What is still
//! wanted is kept on disk, so a restart forgets none.

use crate::event::AttachmentDescriptor;
use crate::outbound::lock;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{AttachmentRef, InboundParams, OffsetFile, now_ms};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// How long a file is asked for before its sender is told it never came. Chosen by the agent
/// fixing #4077 on 2026-12-27, a guess with room to spare: the one photo timed came within about
/// a minute, a long video on a slow line takes longer, and by then its sender should hear of it.
const ASK_FOR_MS: u64 = 15 * 60 * 1000;
/// The shortest and longest wait between two asks; in between, it is as long as the file has
/// been wanted. Same author and date: soon enough to join the turn on its message, and rare
/// enough not to fill BlueBubbles' log. A guess.
const ASK_EVERY_MS: (u64, u64) = (2_000, 60_000);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LateFile {
    /// Its message, without words or files, under the key the file goes to the host by.
    pub(crate) params: InboundParams,
    pub(crate) desc: AttachmentDescriptor,
    pub(crate) slot: AttachmentRef,
    since_ms: u64,
    next_ms: u64,
}

impl LateFile {
    pub(crate) fn is_over(&self, now: u64) -> bool {
        now.saturating_sub(self.since_ms) >= ASK_FOR_MS
    }
}

pub(crate) struct LateFiles {
    file: OffsetFile<Vec<LateFile>>,
    wanted: Mutex<Vec<LateFile>>,
    telemetry: Arc<dyn TelemetrySink>,
}

/// Files booked for a message on its way to the host. While it is held nothing else is booked, so
/// the same message brought twice at once books its files once.
pub(crate) struct Booked<'a> {
    late: &'a LateFiles,
    wanted: MutexGuard<'a, Vec<LateFile>>,
    /// Those this message added; the rest were wanted already.
    added: Vec<String>,
}

impl Booked<'_> {
    /// Forgets the files this message added.
    pub(crate) fn drop_added(mut self) {
        let added = std::mem::take(&mut self.added);
        if !added.is_empty() {
            self.wanted
                .retain(|f| !added.contains(&f.params.idempotency_key));
            self.late.save(&self.wanted);
        }
    }
}

impl LateFiles {
    pub(crate) fn open(path: PathBuf, telemetry: Arc<dyn TelemetrySink>) -> Self {
        let file = OffsetFile::new(path);
        let (wanted, error) = match file.load() {
            Ok(wanted) => (wanted.unwrap_or_default(), None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let late = Self {
            file,
            wanted: Mutex::new(wanted),
            telemetry,
        };
        if let Some(e) = error {
            late.report(&e);
        }
        late
    }

    /// Books `files`, which came with the message `params`.
    pub(crate) fn book(
        &self,
        params: &InboundParams,
        files: Vec<(AttachmentDescriptor, AttachmentRef)>,
        now: u64,
    ) -> Booked<'_> {
        let mut wanted = lock(&self.wanted);
        let mut added = Vec::new();
        for (desc, slot) in files {
            let key = format!("late-file:{}", desc.guid);
            if wanted.iter().any(|f| f.params.idempotency_key == key) {
                continue;
            }
            let mut params = params.clone();
            params.idempotency_key.clone_from(&key);
            params.content_blocks.clear();
            params.attachments.clear();
            if let Some(meta) = params.transport_meta.as_object_mut() {
                meta.remove("attachment_errors");
            }
            added.push(key);
            wanted.push(LateFile {
                params,
                desc,
                slot,
                since_ms: now,
                next_ms: now + ASK_EVERY_MS.0,
            });
        }
        if !added.is_empty() {
            self.save(&wanted);
        }
        Booked {
            late: self,
            wanted,
            added,
        }
    }

    /// The files to ask for by `now`, each put off until its next turn. That isn't saved: after a
    /// restart a file may be asked for early, which does no harm.
    pub(crate) fn due(&self, now: u64) -> Vec<LateFile> {
        let mut wanted = lock(&self.wanted);
        (wanted.iter_mut().filter(|f| f.next_ms <= now))
            .map(|f| {
                let waited = now.saturating_sub(f.since_ms);
                f.next_ms = now + waited.clamp(ASK_EVERY_MS.0, ASK_EVERY_MS.1);
                f.clone()
            })
            .collect()
    }

    pub(crate) fn done(&self, key: &str) {
        let mut wanted = lock(&self.wanted);
        wanted.retain(|f| f.params.idempotency_key != key);
        self.save(&wanted);
    }

    /// A list that can't be saved still works until the sense stops.
    fn save(&self, wanted: &Vec<LateFile>) {
        if let Err(e) = self.file.save(wanted) {
            self.report(&e);
        }
    }

    fn report(&self, error: &std::io::Error) {
        self.telemetry.emit(
            TelemetryEvent::new(
                "sense_imessage",
                "late_files_failed",
                Level::Error,
                now_ms(),
            )
            .attr("error", error.to_string()),
        );
    }
}
