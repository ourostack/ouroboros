//! What this sense has sent, kept in a file so a restart does not send it again.
//!
//! The host sends an answer it holds no receipt for again under the same key. Teams takes a
//! repeat as a new message, so only this record tells the two apart.

use crate::hub::{Bounded, emit};
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{DeliveryReceipt, OffsetFile};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// Answers remembered. Set with this file in December 2026 as a guess at far more than one agent
/// sends in the ten minutes the host goes on resending for; raise it if a repeat ever gets past.
const REMEMBERED: usize = 512;

/// How far one message got.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Delivery {
    /// The parts Teams took, when there are more to post.
    Partial(Vec<String>),
    /// The same, with the next part on its way: whether Teams took that one is not known.
    Sending(Vec<String>),
    Done(DeliveryReceipt),
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    deliveries: Vec<(String, Delivery)>,
    streams: Vec<(String, String)>,
}

pub(crate) struct Ledger {
    deliveries: Bounded<Delivery>,
    /// The message each open stream writes in, by the host's stream id.
    streams: Bounded<String>,
    file: Option<OffsetFile<Saved>>,
    telemetry: Arc<dyn TelemetrySink>,
}

impl Ledger {
    /// In memory only without a `path`. A file that cannot be read starts an empty record.
    pub fn open(path: Option<PathBuf>, telemetry: Arc<dyn TelemetrySink>) -> Self {
        let mut ledger = Self {
            deliveries: Bounded::new(REMEMBERED),
            streams: Bounded::new(REMEMBERED),
            file: path.map(OffsetFile::new),
            telemetry,
        };
        match ledger.file.as_ref().map(OffsetFile::load) {
            Some(Ok(Some(saved))) => {
                for (key, delivery) in saved.deliveries {
                    ledger.deliveries.insert(&key, delivery);
                }
                for (stream, message) in saved.streams {
                    ledger.streams.insert(&stream, message);
                }
            }
            Some(Err(e)) => ledger.report("deliveries_not_read", &e),
            Some(Ok(None)) | None => {}
        }
        ledger
    }

    pub fn delivery(&self, key: &str) -> Option<&Delivery> {
        self.deliveries.get(key)
    }

    pub fn record(&mut self, key: &str, delivery: Delivery) {
        self.deliveries.insert(key, delivery);
        self.save();
    }

    pub fn stream(&self, stream: &str) -> Option<&String> {
        self.streams.get(stream)
    }

    pub fn stream_opened(&mut self, stream: &str, message: &str) {
        self.streams.insert(stream, message.into());
        self.save();
    }

    pub fn stream_ended(&mut self, stream: &str) {
        if self.streams.remove(stream).is_some() {
            self.save();
        }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let saved = Saved {
            deliveries: self.deliveries.entries(),
            streams: self.streams.entries(),
        };
        // The message still goes out: a restart that repeats it is better than silence.
        if let Err(e) = file.save(&saved) {
            self.report("deliveries_not_saved", &e);
        }
    }

    fn report(&self, event: &'static str, e: &std::io::Error) {
        let error = [("error", e.to_string().into())];
        emit(self.telemetry.as_ref(), event, Level::Warn, &error);
    }
}
