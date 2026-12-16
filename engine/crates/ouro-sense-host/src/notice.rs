//! Deterministic outbound notice router: dedup and exponential backoff persisted in SQLite
//! (so a restart does not replay a notice), a per-channel rate limit, and the pause switch.

use crate::config::HostConfig;
use ouro_arc::{ArcError, ArcStore, BackoffDecision, BackoffPolicy, NoticeDecision, NoticePolicy};

pub const PAUSE_FLAG: &str = "paused";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Where it would be sent (a transport or conversation key).
    pub channel: String,
    /// Same condition, same key: only the ladder decides whether it goes out again.
    pub dedupe_key: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeOutcome {
    Sent {
        text: String,
        summarized: u64,
    },
    Suppressed {
        next_allowed_ms: u64,
    },
    RateLimited,
    /// The owner paused proactive notes.
    Paused,
}

pub struct NoticeRouter {
    store: ArcStore,
    backoff: BackoffPolicy,
    rate: NoticePolicy,
}

impl NoticeRouter {
    pub fn new(store: ArcStore, config: &HostConfig) -> Self {
        Self {
            store,
            backoff: config.notice_backoff.clone(),
            rate: NoticePolicy {
                // Dedup is the backoff ladder's job; this only enforces the rate window.
                dedup_window_ms: 0,
                rate_window_ms: 60_000,
                rate_limit: 5,
            },
        }
    }

    pub fn is_paused(&self) -> Result<bool, ArcError> {
        self.store.flag(PAUSE_FLAG)
    }

    pub fn set_paused(&self, paused: bool, now_ms: u64) -> Result<(), ArcError> {
        self.store.set_flag(PAUSE_FLAG, paused, now_ms)
    }

    /// Decides whether a proactive `notice` goes out now. The caller sends only on `Sent`.
    pub fn admit(&self, notice: &Notice, now_ms: u64) -> Result<NoticeOutcome, ArcError> {
        if self.is_paused()? {
            return Ok(NoticeOutcome::Paused);
        }
        self.admit_reply(notice, now_ms)
    }

    /// Same dedup, backoff and rate limit for a notice that answers a person who just wrote
    /// (a pause only stops unprompted notes, never replies).
    pub fn admit_reply(&self, notice: &Notice, now_ms: u64) -> Result<NoticeOutcome, ArcError> {
        match self.store.admit_backoff_notice(
            &notice.channel,
            &notice.dedupe_key,
            now_ms,
            &self.backoff,
        )? {
            BackoffDecision::Suppressed { next_allowed_ms } => {
                Ok(NoticeOutcome::Suppressed { next_allowed_ms })
            }
            BackoffDecision::Send { summarized } => {
                let key = format!("rate:{}", notice.dedupe_key);
                if self
                    .store
                    .admit_notice(&notice.channel, &key, now_ms, &self.rate)?
                    == NoticeDecision::RateLimited
                {
                    return Ok(NoticeOutcome::RateLimited);
                }
                let text = if summarized > 0 {
                    format!("{} ({summarized} similar notices held back)", notice.text)
                } else {
                    notice.text.clone()
                };
                Ok(NoticeOutcome::Sent { text, summarized })
            }
        }
    }

    /// Whether the host may send a presence reply into `channel` now (see [`crate::presence`]):
    /// never while outbound is paused, and within the channel's notice rate limit, which it
    /// shares with every other note the host sends there. `Sent` carries no text.
    pub fn admit_presence(&self, channel: &str, now_ms: u64) -> Result<NoticeOutcome, ArcError> {
        if self.is_paused()? {
            return Ok(NoticeOutcome::Paused);
        }
        if self
            .store
            .admit_notice(channel, "rate:presence", now_ms, &self.rate)?
            == NoticeDecision::RateLimited
        {
            return Ok(NoticeOutcome::RateLimited);
        }
        Ok(NoticeOutcome::Sent {
            text: String::new(),
            summarized: 0,
        })
    }

    /// The condition cleared; the next occurrence is announced immediately again.
    pub fn resolve(&self, channel: &str, dedupe_key: &str) -> Result<bool, ArcError> {
        self.store.clear_backoff(channel, dedupe_key)
    }
}
