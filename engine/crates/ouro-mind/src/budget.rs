//! The context budget: `context.maxTokens` and `context.contextMargin` from `agent.json`
//! (docs/design/context.md). Shared by prompt assembly and [`crate::context::trim_messages`].

use crate::bundle::ContextSettings;

/// Baseline context window when a model's catalog window is unknown and `agent.json`
/// does not specify a tighter `context.maxTokens` ceiling.
pub const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// `context.contextMargin` when `agent.json` leaves it out.
/// 50 percent: Slugger 2026-12-28, at 20 the turn after a cut was cut again 83% of the time, and
/// each cut makes the provider read the chat afresh; measured on five days of one agent's log.
pub const DEFAULT_CONTEXT_MARGIN: u8 = 50;

/// What a conversation may take of a model's window, and how far a trim cuts it.
///
/// A request is a fixed part (the instructions and the tool descriptions, which no trim can
/// shorten) and the chat. The chat has the room the fixed part leaves under `context.maxTokens`.
/// Past that room it is cut to `contextMargin` percent less, so the next turns fit without a cut.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextBudget {
    /// The model's window, or `context.maxTokens` when that is less.
    pub context_window: usize,
    /// Percent of the chat's room a trim leaves free (`context.contextMargin`, 0 to 100).
    pub context_margin: u8,
    /// Tokens of each request that aren't the chat.
    pub fixed_tokens: usize,
    /// The model's own window.
    model_window: usize,
    /// The most a request may measure while the model has room for its longest answer.
    sendable: usize,
    /// The provider refused the request, so the answer keeps all its room.
    refused: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetReport {
    pub used_tokens: usize,
    pub context_window: usize,
    /// `used_tokens / context_window`.
    pub ratio: f64,
    /// Where a trim brings the request back to ([`ContextBudget::target_tokens`]).
    pub target_tokens: usize,
    /// `used_tokens` is over [`ContextBudget::trims_past`], so the next turn trims.
    pub trims: bool,
    pub headroom_tokens: usize,
}

impl ContextBudget {
    pub fn new(context_window: usize, context_margin: u8) -> Self {
        Self {
            context_window,
            context_margin: context_margin.min(100),
            fixed_tokens: 0,
            model_window: context_window,
            sendable: context_window,
            refused: false,
        }
    }

    /// The budget for a model with a window of `model_window` tokens that may answer with up to
    /// `reply_tokens`.
    pub fn for_model(model_window: usize, reply_tokens: usize, settings: &ContextSettings) -> Self {
        let context_window = settings
            .max_tokens
            .map_or(model_window, |cap| cap.min(model_window));
        // Half the window: Claude 2026-12-28, a small model of unknown output limit is asked for
        // more than its whole window, and still needs a chat; guess.
        let reply = reply_tokens.min(model_window / 2);
        Self {
            model_window,
            sendable: model_window - reply,
            ..Self::new(context_window, settings.context_margin)
        }
    }

    /// This budget for requests whose instructions and tool descriptions take `fixed_tokens`.
    pub fn with_fixed(self, fixed_tokens: usize) -> Self {
        Self {
            fixed_tokens,
            ..self
        }
    }

    /// This budget for cutting a request the provider refused as too long. Some providers count
    /// the longest answer against the window too, so the chat takes none of its room.
    pub fn after_refusal(&self) -> Self {
        Self {
            refused: true,
            ..self.clone()
        }
    }

    /// The tokens the chat may take before a trim.
    fn chat_room(&self) -> usize {
        let most = self.context_window.min(self.sendable);
        // A quarter of maxTokens: Claude 2026-12-28, when the fixed part nearly fills maxTokens the
        // chat goes over it by this much, since with no room every turn would wipe the chat; guess.
        // Half of what the model has left: Claude 2026-12-28, the chat and a shorter answer both
        // need some of it; guess.
        let left = if self.refused {
            self.sendable.saturating_sub(self.fixed_tokens)
        } else {
            self.model_window.saturating_sub(self.fixed_tokens) / 2
        };
        let least = (self.context_window / 4).min(left);
        most.saturating_sub(self.fixed_tokens).max(least)
    }

    /// A request that measures more than this is trimmed before it goes.
    pub fn trims_past(&self) -> usize {
        self.fixed_tokens + self.chat_room()
    }

    /// Where a trim stops: the fixed part and `100 − contextMargin` percent of the chat's room.
    pub fn target_tokens(&self) -> usize {
        self.fixed_tokens + self.chat_room() * (100 - usize::from(self.context_margin)) / 100
    }

    /// Whether a request of `known` tokens, by what the provider counted before, may have been
    /// refused as too long: under half the window, that count can't be right.
    pub fn explains_refusal(&self, known: usize) -> bool {
        // Half the window: Claude 2026-12-29, v1 allows for a request twice as long as it looked;
        // guess.
        known >= self.model_window / 2
    }

    /// What to take a request for when the provider refused it as too long. `known` is its size by
    /// what the provider counted before. Without one the chat is taken to fill its room twice, as
    /// in v1. Always at least the window, and past [`Self::trims_past`], so a refused request is
    /// cut and sent again even when the chat has no room at all.
    pub fn refused_tokens(&self, known: Option<usize>) -> usize {
        let size = known.unwrap_or(self.fixed_tokens + self.chat_room() * 2);
        size.max(self.model_window).max(self.trims_past() + 1)
    }

    pub fn assess(&self, used_tokens: usize) -> BudgetReport {
        BudgetReport {
            used_tokens,
            context_window: self.context_window,
            ratio: used_tokens as f64 / self.context_window.max(1) as f64,
            target_tokens: self.target_tokens(),
            trims: used_tokens > self.trims_past(),
            headroom_tokens: self.context_window.saturating_sub(used_tokens),
        }
    }
}
