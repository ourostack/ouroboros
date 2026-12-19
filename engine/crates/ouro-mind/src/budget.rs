//! The context budget: `context.maxTokens` and `context.contextMargin` from `agent.json`
//! (docs/design/context.md). Shared by prompt assembly and [`crate::context::trim_messages`].

use crate::bundle::ContextSettings;

/// Baseline context window when a model's catalog window is unknown and `agent.json`
/// does not specify a tighter `context.maxTokens` ceiling.
pub const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// `context.contextMargin` when `agent.json` leaves it out: the percent of the window kept free.
pub const DEFAULT_CONTEXT_MARGIN: u8 = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct ContextBudget {
    pub context_window: usize,
    /// Percent of `context_window` kept free (`context.contextMargin`, 0 to 100).
    pub context_margin: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetReport {
    pub used_tokens: usize,
    pub context_window: usize,
    /// `used_tokens / context_window`.
    pub ratio: f64,
    /// Where trimming brings the history back to: `maxTokens × (1 − contextMargin/100)`.
    pub target_tokens: usize,
    /// `used_tokens` is over `target_tokens`, so the next turn trims.
    pub over_target: bool,
    pub headroom_tokens: usize,
}

impl ContextBudget {
    pub fn new(context_window: usize, context_margin: u8) -> Self {
        Self {
            context_window,
            context_margin: context_margin.min(100),
        }
    }

    pub fn from_settings(context_window: usize, settings: &ContextSettings) -> Self {
        Self::new(context_window, settings.context_margin)
    }

    /// `maxTokens × (1 − contextMargin/100)`, as v1's `trimMessages` computes it.
    pub fn target_tokens(&self) -> usize {
        self.context_window * (100 - usize::from(self.context_margin)) / 100
    }

    pub fn assess(&self, used_tokens: usize) -> BudgetReport {
        BudgetReport {
            used_tokens,
            context_window: self.context_window,
            ratio: used_tokens as f64 / self.context_window.max(1) as f64,
            target_tokens: self.target_tokens(),
            over_target: used_tokens > self.target_tokens(),
            headroom_tokens: self.context_window.saturating_sub(used_tokens),
        }
    }
}
