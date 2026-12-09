//! Deterministic context budgeting shared by prompt assembly and compaction.

use crate::bundle::ContextSettings;

/// Baseline context window when a model's catalog window is unknown and `agent.json`
/// does not specify a tighter `context.maxTokens` ceiling.
pub const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// Floor of the reserved summarization headroom (RFC 0001 §4.3).
const MIN_RESERVE_TOKENS: usize = 8_000;

#[derive(Debug, Clone, PartialEq)]
pub struct ContextBudget {
    pub context_window: usize,
    pub soft_ratio: f64,
    pub hard_ratio: f64,
    /// Tokens always left free so a summarization request can run.
    pub reserve_tokens: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetState {
    Ok,
    /// At or above the soft threshold: the `beforeTrim` flush and compaction are due.
    Soft,
    /// At or above the hard threshold: truncate oversized outputs and run an emergency pass.
    Hard,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetReport {
    pub used_tokens: usize,
    pub context_window: usize,
    /// `used_tokens / context_window`.
    pub ratio: f64,
    pub state: BudgetState,
    pub soft_threshold_tokens: usize,
    pub hard_threshold_tokens: usize,
    pub headroom_tokens: usize,
    pub reserve_tokens: usize,
}

impl ContextBudget {
    pub fn new(
        context_window: usize,
        soft_ratio: f64,
        hard_ratio: f64,
        reserve_tokens: usize,
    ) -> Self {
        Self {
            context_window,
            soft_ratio,
            hard_ratio,
            reserve_tokens,
        }
    }

    /// `max(8,000, 2 x max_output_tokens)`.
    pub fn default_reserve(max_output_tokens: u32) -> usize {
        MIN_RESERVE_TOKENS.max(2 * max_output_tokens as usize)
    }

    pub fn from_settings(
        context_window: usize,
        max_output_tokens: u32,
        settings: &ContextSettings,
    ) -> Self {
        Self::new(
            context_window,
            settings.soft_compaction_ratio,
            settings.hard,
            settings
                .compaction_reserve_tokens
                .unwrap_or_else(|| Self::default_reserve(max_output_tokens)),
        )
    }

    /// The soft threshold, lowered so at least the reserve stays free. The reserve is capped at
    /// half the window so a tiny window cannot make every turn compact.
    pub fn soft_threshold(&self) -> usize {
        let by_ratio = (self.context_window as f64 * self.soft_ratio) as usize;
        let reserve = self.reserve_tokens.min(self.context_window / 2);
        by_ratio.min(self.context_window - reserve)
    }

    pub fn hard_threshold(&self) -> usize {
        let by_ratio = (self.context_window as f64 * self.hard_ratio) as usize;
        by_ratio.max(self.soft_threshold())
    }

    pub fn assess(&self, used_tokens: usize) -> BudgetReport {
        let state = if used_tokens >= self.hard_threshold() {
            BudgetState::Hard
        } else if used_tokens >= self.soft_threshold() {
            BudgetState::Soft
        } else {
            BudgetState::Ok
        };
        BudgetReport {
            used_tokens,
            context_window: self.context_window,
            ratio: used_tokens as f64 / self.context_window.max(1) as f64,
            state,
            soft_threshold_tokens: self.soft_threshold(),
            hard_threshold_tokens: self.hard_threshold(),
            headroom_tokens: self.context_window.saturating_sub(used_tokens),
            reserve_tokens: self.reserve_tokens,
        }
    }
}
