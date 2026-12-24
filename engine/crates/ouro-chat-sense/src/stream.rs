//! Streaming-edit throttling. Platforms rate-limit message edits, so partial text is sent at
//! most every `min_interval_ms`: at once when it grew enough to matter, otherwise on the next
//! [`StreamSession::held_back`]. The final text is always delivered, and a stream that stalls
//! without a final is closed.

#[derive(Debug, Clone)]
pub struct StreamThrottle {
    pub min_interval_ms: u64,
    pub min_delta_chars: usize,
    pub stall_ms: u64,
}

impl Default for StreamThrottle {
    fn default() -> Self {
        Self {
            min_interval_ms: 1_000,
            min_delta_chars: 24,
            stall_ms: 15_000,
        }
    }
}

#[derive(Debug)]
pub struct StreamSession {
    throttle: StreamThrottle,
    shown: Option<String>,
    latest: String,
    last_edit_ms: u64,
    last_update_ms: u64,
    finalized: bool,
}

impl StreamSession {
    pub fn new(throttle: StreamThrottle, now_ms: u64) -> Self {
        Self {
            throttle,
            shown: None,
            latest: String::new(),
            last_edit_ms: now_ms,
            last_update_ms: now_ms,
            finalized: false,
        }
    }

    /// Takes the full text so far; returns text to show now, or `None` while throttled.
    pub fn update(&mut self, full_text: &str, now_ms: u64) -> Option<String> {
        if self.finalized {
            return None;
        }
        self.latest = full_text.to_string();
        self.last_update_ms = now_ms;
        let shown_len = self.shown.as_ref().map_or(0, String::len);
        let first = self.shown.is_none() && !full_text.trim().is_empty();
        let due = now_ms.saturating_sub(self.last_edit_ms) >= self.throttle.min_interval_ms
            && full_text.len().saturating_sub(shown_len) >= self.throttle.min_delta_chars;
        if first || due {
            self.last_edit_ms = now_ms;
            self.shown = Some(full_text.to_string());
            return Some(full_text.to_string());
        }
        None
    }

    /// The final edit; `None` only when the exact final text is already on screen.
    pub fn finalize(&mut self, full_text: &str) -> Option<String> {
        if self.finalized {
            return None;
        }
        self.finalized = true;
        self.latest = full_text.to_string();
        if self.shown.as_deref() == Some(full_text) {
            return None;
        }
        self.shown = Some(full_text.to_string());
        Some(full_text.to_string())
    }

    /// Text [`Self::update`] held back that is due now, so a pause in the writing never leaves
    /// half a sentence on screen.
    pub fn held_back(&mut self, now_ms: u64) -> Option<String> {
        if self.finalized
            || now_ms.saturating_sub(self.last_edit_ms) < self.throttle.min_interval_ms
            || self.latest.trim().is_empty()
            || self.shown.as_ref() == Some(&self.latest)
        {
            return None;
        }
        self.last_edit_ms = now_ms;
        self.shown = Some(self.latest.clone());
        self.shown.clone()
    }

    /// For a stream the host stopped finishing: flush the latest text once it has been idle
    /// past the stall limit, and close the stream.
    pub fn flush_stalled(&mut self, now_ms: u64) -> Option<String> {
        if self.finalized || now_ms.saturating_sub(self.last_update_ms) < self.throttle.stall_ms {
            return None;
        }
        let latest = self.latest.clone();
        self.finalize(&latest)
    }

    pub fn is_finalized(&self) -> bool {
        self.finalized
    }
}
