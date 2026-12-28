//! Files BlueBubbles didn't have yet when their message came.
//!
//! BlueBubbles posts a message as soon as Messages writes it, often before Messages has its photo,
//! and answers HTTP 500 for a file that isn't on disk. The message goes ahead without the file, and
//! the file is asked for again until it comes ([`crate::Webhook::fetch_late`]). What is still
//! wanted is kept on disk, so a restart forgets none.

use crate::event::AttachmentDescriptor;
use crate::outbound::lock;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{AttachmentRef, InboundAck, InboundParams, OffsetFile, now_ms};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// How long BlueBubbles may answer that it doesn't have a file before its sender is told it never
/// came. Only time spent being refused counts: not the hours this Mac was off, nor BlueBubbles.
/// Chosen by the agent fixing #4077 on 2026-12-27, a guess with room to spare: the one photo
/// timed came within about a minute, a long video on a slow line takes longer, and by then its
/// sender should hear of it.
const REFUSED_FOR_MS: u64 = 15 * 60 * 1000;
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
    /// Whether the host has the message. Until it does the file waits: the message comes again,
    /// perhaps with the file.
    handed: bool,
    since_ms: u64,
    next_ms: u64,
    /// The wait before the next ask, and all of those that ended in a refusal.
    wait_ms: u64,
    refused_ms: u64,
}

pub(crate) struct LateFiles {
    file: OffsetFile<Vec<LateFile>>,
    wanted: Mutex<Vec<LateFile>>,
    telemetry: Arc<dyn TelemetrySink>,
}

/// The late files while one message goes to the host. Nothing else is booked or sent meanwhile, so
/// a file goes with its message or after it, never both.
pub(crate) struct Booked<'a> {
    late: &'a LateFiles,
    wanted: MutexGuard<'a, Vec<LateFile>>,
    /// The keys this message added; its other files were wanted already.
    added: Vec<String>,
}

impl Booked<'_> {
    /// Settles the message's files, `guids`, by the host's answer. It brought `settled`, or told of
    /// them as lost.
    pub(crate) fn settle(mut self, ack: &InboundAck, guids: &[&str], settled: &[&str]) {
        if self.wanted.is_empty() {
            return;
        }
        let added = std::mem::take(&mut self.added);
        self.wanted.retain(|f| {
            let guid = f.desc.guid.as_str();
            if !ack.accepted {
                // No turn answers this person, so none needs the file.
                !guids.contains(&guid)
            } else if ack.duplicate {
                // The first time, the message came whole or booked its files itself.
                !added.contains(&f.params.idempotency_key)
            } else {
                !settled.contains(&guid)
            }
        });
        for f in self.wanted.iter_mut() {
            f.handed |= guids.contains(&f.desc.guid.as_str());
        }
        self.late.save(&self.wanted);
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

    /// Books `files`, which are late for the message `params`, about to go to the host.
    pub(crate) fn book(
        &self,
        params: &InboundParams,
        files: Vec<(AttachmentDescriptor, AttachmentRef)>,
        now: u64,
    ) -> Booked<'_> {
        let mut wanted = lock(&self.wanted);
        let mut added = Vec::new();
        for (desc, slot) in files {
            if wanted.iter().any(|f| f.desc.guid == desc.guid) {
                continue;
            }
            let key = format!("late-file:{}:{}", params.idempotency_key, desc.guid);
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
                handed: false,
                since_ms: now,
                next_ms: now + ASK_EVERY_MS.0,
                wait_ms: ASK_EVERY_MS.0,
                refused_ms: 0,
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

    /// The file to ask for next, if one is due by `now`, put off until its next turn. That isn't
    /// saved: after a restart a file may be asked for early, which does no harm.
    pub(crate) fn next_due(&self, now: u64) -> Option<LateFile> {
        let mut wanted = lock(&self.wanted);
        let due = wanted
            .iter_mut()
            .filter(|f| f.handed && f.next_ms <= now)
            .min_by_key(|f| f.next_ms)?;
        let asked = due.clone();
        let waited = now.saturating_sub(due.since_ms);
        due.wait_ms = waited.clamp(ASK_EVERY_MS.0, ASK_EVERY_MS.1);
        due.next_ms = now + due.wait_ms;
        Some(asked)
    }

    /// Notes that BlueBubbles answered it doesn't have `file`, and says whether to give it up.
    pub(crate) fn refused(&self, file: &LateFile) -> bool {
        let mut wanted = lock(&self.wanted);
        let key = &file.params.idempotency_key;
        let Some(f) = (wanted.iter_mut()).find(|f| f.params.idempotency_key == *key) else {
            return false;
        };
        f.refused_ms += file.wait_ms;
        let over = f.refused_ms >= REFUSED_FOR_MS;
        self.save(&wanted);
        over
    }

    /// Sends a file under `key`, unless its message has since brought it. It stays wanted until
    /// the host takes it.
    pub(crate) fn send(&self, key: &str, send: impl FnOnce() -> bool) {
        let mut wanted = lock(&self.wanted);
        if wanted.iter().any(|f| f.params.idempotency_key == key) && send() {
            wanted.retain(|f| f.params.idempotency_key != key);
            self.save(&wanted);
        }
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
