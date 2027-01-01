//! How long a message that goes in parts may take: long text, files or both. The sense that sends it and the host that waits for its
//! receipt both read these, so the host never gives up on a send that is still going.

use std::time::Duration;

/// The time each step of such a message gets.
#[derive(Debug, Clone)]
pub struct UploadTimes {
    /// To reach the service, on top of the time a file's size earns.
    pub connect: Duration,
    /// The slowest connection waited for. On a slower one a large upload is stopped partway, so
    /// the file isn't there and the agent hears that.
    pub bytes_per_second: u64,
    /// For the service to answer once it has everything.
    pub answer: Duration,
    /// Every part of the text starts within this, and then has as long again to arrive.
    pub words: Duration,
    /// What the host waits beyond all of that.
    pub spare: Duration,
}

impl Default for UploadTimes {
    fn default() -> Self {
        // #5533 2026-12-30: these are guesses, not measured. They have to cover a 20 MB file at
        // 2 Mbps, and stay short enough that a stalled send is reported within a few minutes. The
        // answer's time also covers what the system still holds of a file it has taken from us.
        Self {
            connect: Duration::from_secs(10),
            bytes_per_second: 100_000,
            answer: Duration::from_secs(60),
            words: Duration::from_secs(30),
            spare: Duration::from_secs(20),
        }
    }
}

impl UploadTimes {
    /// How long one try at a file of `bytes` may take to hand it over.
    pub fn hand_over(&self, bytes: u64) -> Duration {
        self.connect + Duration::from_millis(bytes * 1_000 / self.bytes_per_second.max(1))
    }

    /// How long files of these sizes may take. Each may be tried twice: as a picture, then as a
    /// document.
    pub fn files(&self, sizes: impl IntoIterator<Item = u64>) -> Duration {
        (sizes.into_iter())
            .map(|bytes| (self.hand_over(bytes) + self.answer) * 2)
            .sum()
    }

    /// How long the host waits for a message with files of these sizes.
    pub fn whole_message(&self, sizes: impl IntoIterator<Item = u64>) -> Duration {
        // The last part of the text may start just before its time is up, and wait as long again.
        self.words * 2 + self.files(sizes) + self.spare
    }
}
