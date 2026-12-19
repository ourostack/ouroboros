//! Mind layer of Ouroboros v2: bundle loading, prompt assembly and budgeting, context trimming,
//! and reflection (episodes, promises and psyche proposals from finished conversation).
//!
//! Depends on `ouro-core`, and on `ouro-arc` for the episode records reflection writes: models
//! are reached through `ModelExecutor`, tools through `ToolExecutor`, so this crate stays below
//! the provider and tool layers.

pub mod budget;
pub mod bundle;
pub mod context;
pub mod desk;
pub mod diagnostics;
pub mod extract;
mod fsutil;
mod migration;
pub mod prompt;
pub mod reflection;
pub mod scheduler_settings;
pub mod testing;

pub use budget::{BudgetReport, ContextBudget, DEFAULT_CONTEXT_MARGIN, DEFAULT_CONTEXT_WINDOW};
pub use bundle::{
    AgentConfig, Bundle, BundleError, BundleMeta, ContextSettings, Habit, Lane, LaneName,
    PSYCHE_FILES, PresenceConfig, PsycheFile, SenseConfig, ShellConfig, ShellNetworkMode, Skill,
    VaultCoordinates, expand_tilde,
};
pub use context::{TrimReport, message_turns, trim_messages};
pub use desk::{DeskEntry, DeskError, DeskKind, DeskRecord};
pub use diagnostics::{Diagnostic, RepairActor, Severity};
pub use prompt::{AssembledPrompt, CacheBreakpoints, PromptInput, ToolCatalogBreakpoint, assemble};
pub use reflection::{
    CorrectionSignal, EpisodeDraft, KnownPerson, PromiseCandidate, PsycheConfig, PsycheProposal,
    PsycheReview, Reflection, ReflectionConfig, ReflectionError, ReflectionWindow,
    ground_reflection_reply, propose_psyche_updates, reflect, reflect_with_model,
    reflection_request,
};
pub use scheduler_settings::{QuietHours, SchedulerSettings};
