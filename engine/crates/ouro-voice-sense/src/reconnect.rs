//! Socket-drop reconnect, keepalive monitoring, and bounded turn-boundary audio ring buffering.
//!
//! Ensures a transient OpenAI Realtime or SIP WebSocket drop never kills an active phone call
//! or leaves the caller in dead air: caller audio frames buffer cleanly while reconnecting and
//! flush immediately once the replacement socket connects.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// One timestamped inbound caller audio frame buffered across turn boundaries or reconnects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    pub bytes: Vec<u8>,
}

/// Bounded ring buffer of audio chunks; drops the oldest chunks when full so memory stays
/// strictly capped during a prolonged reconnect.
#[derive(Debug, Clone)]
pub struct AudioRingBuffer {
    max_chunks: usize,
    max_bytes: usize,
    total_bytes: usize,
    dropped_chunks: u64,
    chunks: VecDeque<AudioChunk>,
}

impl AudioRingBuffer {
    pub fn new(max_chunks: usize, max_bytes: usize) -> Self {
        Self {
            max_chunks: max_chunks.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            dropped_chunks: 0,
            chunks: VecDeque::new(),
        }
    }

    pub fn push(&mut self, chunk: AudioChunk) {
        if chunk.bytes.len() > self.max_bytes {
            self.dropped_chunks = self.dropped_chunks.saturating_add(1);
            return;
        }
        while self.chunks.len() >= self.max_chunks
            || self.total_bytes.saturating_add(chunk.bytes.len()) > self.max_bytes
        {
            if let Some(old) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
                self.dropped_chunks = self.dropped_chunks.saturating_add(1);
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.bytes.len());
        self.chunks.push_back(chunk);
    }

    pub fn drain_all(&mut self) -> Vec<AudioChunk> {
        self.total_bytes = 0;
        self.chunks.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconnectConfig {
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub max_attempts: u32,
    pub keepalive_interval_ms: u64,
    pub pong_timeout_ms: u64,
    pub buffer_max_chunks: usize,
    pub buffer_max_bytes: usize,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            base_backoff_ms: 200,
            max_backoff_ms: 5_000,
            max_attempts: 8,
            keepalive_interval_ms: 10_000,
            pong_timeout_ms: 5_000,
            buffer_max_chunks: 500,
            buffer_max_bytes: 512 * 1024,
        }
    }
}

impl ReconnectConfig {
    pub fn backoff_ms(&self, attempt: u32) -> u64 {
        let shift = attempt.saturating_sub(1).min(16);
        let factor = 1u64 << shift;
        self.base_backoff_ms
            .saturating_mul(factor)
            .min(self.max_backoff_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Connected,
    Reconnecting { attempt: u32, next_retry_ms: u64 },
    Closed,
    Exhausted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepaliveAction {
    None,
    SendPing,
    /// Missed pong past `pong_timeout_ms`: treat the socket as dead and reconnect cleanly.
    ReconnectNow {
        attempt: u32,
        next_retry_ms: u64,
    },
    /// Exceeded `max_attempts`: surface a terminal failure so the caller hears a clean closing
    /// line rather than indefinite dead air.
    GiveUp,
}

/// Manages one live Realtime/SIP upstream connection across transient drops without dropping the
/// caller's phone leg.
#[derive(Debug, Clone)]
pub struct RealtimeSessionManager {
    cfg: ReconnectConfig,
    state: LinkState,
    buffer: AudioRingBuffer,
    last_activity_ms: u64,
    pending_ping_since_ms: Option<u64>,
    next_seq: u64,
    reconnect_count: u32,
}

impl RealtimeSessionManager {
    pub fn new(cfg: ReconnectConfig, now_ms: u64) -> Self {
        Self {
            buffer: AudioRingBuffer::new(cfg.buffer_max_chunks, cfg.buffer_max_bytes),
            cfg,
            state: LinkState::Connected,
            last_activity_ms: now_ms,
            pending_ping_since_ms: None,
            next_seq: 1,
            reconnect_count: 0,
        }
    }

    pub fn state(&self) -> LinkState {
        self.state
    }

    pub fn reconnect_count(&self) -> u32 {
        self.reconnect_count
    }

    pub fn buffered_chunks(&self) -> usize {
        self.buffer.len()
    }

    pub fn dropped_chunks(&self) -> u64 {
        self.buffer.dropped_chunks()
    }

    /// Buffers caller audio while reconnecting (or at a turn boundary). When connected, returns
    /// `Some(chunk)` to send immediately; when reconnecting, buffers it for replay.
    pub fn on_inbound_audio(
        &mut self,
        bytes: Vec<u8>,
        duration_ms: u64,
        now_ms: u64,
    ) -> Option<AudioChunk> {
        let chunk = AudioChunk {
            seq: self.next_seq,
            timestamp_ms: now_ms,
            duration_ms,
            bytes,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        match self.state {
            LinkState::Connected => {
                self.last_activity_ms = now_ms;
                Some(chunk)
            }
            LinkState::Reconnecting { .. } => {
                self.buffer.push(chunk);
                None
            }
            LinkState::Closed | LinkState::Exhausted => None,
        }
    }

    /// Buffers turn-boundary audio explicitly even while connected (for example while the
    /// session is committing an input buffer or swapping session config).
    pub fn buffer_turn_boundary(&mut self, bytes: Vec<u8>, duration_ms: u64, now_ms: u64) {
        let chunk = AudioChunk {
            seq: self.next_seq,
            timestamp_ms: now_ms,
            duration_ms,
            bytes,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        self.buffer.push(chunk);
    }

    /// Transitions cleanly into `Reconnecting` on an unexpected socket drop instead of ending the
    /// call. Returns `None` only once `max_attempts` are exhausted.
    pub fn on_socket_drop(&mut self, now_ms: u64) -> Option<(u32, u64)> {
        if self.state == LinkState::Closed {
            return None;
        }
        let next_attempt = match self.state {
            LinkState::Reconnecting { attempt, .. } => attempt.saturating_add(1),
            _ => 1,
        };
        self.pending_ping_since_ms = None;
        if next_attempt > self.cfg.max_attempts {
            self.state = LinkState::Exhausted;
            return None;
        }
        let next_retry_ms = now_ms.saturating_add(self.cfg.backoff_ms(next_attempt));
        self.state = LinkState::Reconnecting {
            attempt: next_attempt,
            next_retry_ms,
        };
        Some((next_attempt, next_retry_ms))
    }

    /// True when the backoff timer has expired and a reconnect attempt should dial now.
    pub fn should_dial_reconnect(&self, now_ms: u64) -> bool {
        matches!(
            self.state,
            LinkState::Reconnecting { next_retry_ms, .. } if now_ms >= next_retry_ms
        )
    }

    /// Marks the replacement socket connected and returns all buffered audio chunks in order for
    /// immediate replay so caller speech during the drop is preserved.
    pub fn on_reconnected(&mut self, now_ms: u64) -> Vec<AudioChunk> {
        self.state = LinkState::Connected;
        self.last_activity_ms = now_ms;
        self.pending_ping_since_ms = None;
        self.reconnect_count = self.reconnect_count.saturating_add(1);
        self.buffer.drain_all()
    }

    pub fn on_pong(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
        self.pending_ping_since_ms = None;
    }

    pub fn on_upstream_frame(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
    }

    /// Periodic keepalive tick: sends pings on idle connected sockets and detects silent
    /// half-open drops before dead air sets in.
    pub fn tick_keepalive(&mut self, now_ms: u64) -> KeepaliveAction {
        match self.state {
            LinkState::Connected => {
                if let Some(sent_at) = self.pending_ping_since_ms {
                    if now_ms.saturating_sub(sent_at) >= self.cfg.pong_timeout_ms {
                        return match self.on_socket_drop(now_ms) {
                            Some((attempt, next_retry_ms)) => KeepaliveAction::ReconnectNow {
                                attempt,
                                next_retry_ms,
                            },
                            None => KeepaliveAction::GiveUp,
                        };
                    }
                    return KeepaliveAction::None;
                }
                if now_ms.saturating_sub(self.last_activity_ms) >= self.cfg.keepalive_interval_ms {
                    self.pending_ping_since_ms = Some(now_ms);
                    return KeepaliveAction::SendPing;
                }
                KeepaliveAction::None
            }
            LinkState::Reconnecting {
                attempt,
                next_retry_ms,
            } => {
                if now_ms >= next_retry_ms {
                    KeepaliveAction::ReconnectNow {
                        attempt,
                        next_retry_ms,
                    }
                } else {
                    KeepaliveAction::None
                }
            }
            LinkState::Exhausted => KeepaliveAction::GiveUp,
            LinkState::Closed => KeepaliveAction::None,
        }
    }

    pub fn close(&mut self) {
        self.state = LinkState::Closed;
        self.pending_ping_since_ms = None;
        let _ = self.buffer.drain_all();
    }
}
