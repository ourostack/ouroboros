//! Typing-indicator keepalive: platforms expire the indicator after a few seconds, so it must
//! be refreshed while the agent is working and stopped the moment it replies.

#[derive(Debug)]
pub struct TypingKeepalive {
    refresh_ms: u64,
    started: bool,
    last_sent: u64,
}

impl TypingKeepalive {
    pub fn new(refresh_ms: u64) -> Self {
        Self {
            refresh_ms,
            started: false,
            last_sent: 0,
        }
    }

    /// True when an indicator should be sent now (first call, then every `refresh_ms`).
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if !self.started || now_ms.saturating_sub(self.last_sent) >= self.refresh_ms {
            self.started = true;
            self.last_sent = now_ms;
            return true;
        }
        false
    }

    pub fn stop(&mut self) {
        self.started = false;
    }

    pub fn is_active(&self) -> bool {
        self.started
    }
}
